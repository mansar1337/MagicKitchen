//! Small CIL form scanner: balanced parens with string literals and `;`
//! comments. Used by the fixer to comment out whole multi-line forms.

/// One CIL "form" (`(keyword ...)`) with byte span and line range.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Form {
    /// Byte offset of the opening `(`.
    pub start: usize,
    /// Byte offset one past the closing `)`.
    pub end: usize,
    /// Byte offset of the first byte of the line containing `start`.
    pub line_start: usize,
    /// Byte offset of the first byte of the line containing `end - 1`.
    pub line_end: usize,
    /// 1-based line of `start`.
    pub first_line: u32,
    /// 1-based line of `end - 1`.
    pub last_line: u32,
    /// Top-level keyword, e.g. `allow`.
    pub keyword: String,
}

/// Token emitted while scanning.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Tok {
    LParen,
    RParen,
    Quoted,
    Comment,
    Word,
}

/// Scans bytes into tokens (offsets into the original slice) while respecting
/// CIL string literals (`"..."` with `\` escapes) and `;` comments.
fn tokenize(bytes: &[u8]) -> Vec<(Tok, usize, usize)> {
    let mut out = Vec::new();
    let mut i = 0;
    let n = bytes.len();
    while i < n {
        let b = bytes[i];
        match b {
            b' ' | b'\t' | b'\r' | b'\n' | 0x0c => {
                i += 1;
            }
            b';' => {
                let start = i;
                while i < n && bytes[i] != b'\n' {
                    i += 1;
                }
                out.push((Tok::Comment, start, i));
            }
            b'(' => {
                out.push((Tok::LParen, i, i + 1));
                i += 1;
            }
            b')' => {
                out.push((Tok::RParen, i, i + 1));
                i += 1;
            }
            b'"' => {
                let start = i;
                i += 1;
                while i < n {
                    match bytes[i] {
                        b'\\' => i = (i + 2).min(n),
                        b'"' => {
                            i += 1;
                            break;
                        }
                        _ => i += 1,
                    }
                }
                out.push((Tok::Quoted, start, i));
            }
            _ => {
                let start = i;
                while i < n
                    && !matches!(
                        bytes[i],
                        b' ' | b'\t' | b'\r' | b'\n' | 0x0c | b'(' | b')' | b';' | b'"'
                    )
                {
                    i += 1;
                }
                out.push((Tok::Word, start, i));
            }
        }
    }
    out
}

/// Compute net paren delta (`(` = +1, `)` = -1) of one line, ignoring
/// characters inside string literals and `;` comments.
pub fn paren_delta(line: &str) -> i64 {
    let bytes = line.as_bytes();
    let mut delta = 0i64;
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b';' => break,
            b'"' => {
                i += 1;
                while i < bytes.len() {
                    match bytes[i] {
                        b'\\' => i = (i + 2).min(bytes.len()),
                        b'"' => {
                            i += 1;
                            break;
                        }
                        _ => i += 1,
                    }
                }
            }
            b'(' => {
                delta += 1;
                i += 1;
            }
            b')' => {
                delta -= 1;
                i += 1;
            }
            _ => i += 1,
        }
    }
    delta
}

fn line_bounds(bytes: &[u8], pos: usize) -> (usize, usize) {
    let line_start = bytes[..pos]
        .iter()
        .rposition(|&b| b == b'\n')
        .map(|p| p + 1)
        .unwrap_or(0);
    let line_end = bytes[pos..]
        .iter()
        .position(|&b| b == b'\n')
        .map(|p| pos + p + 1)
        .unwrap_or(bytes.len());
    (line_start, line_end)
}

/// Byte offset helper: 1-based line -> byte offset of its first byte.
fn line_to_byte(bytes: &[u8], line: u32) -> Option<usize> {
    if line == 0 {
        return None;
    }
    let mut cur = 1u32;
    if cur == line {
        return Some(0);
    }
    for (i, &b) in bytes.iter().enumerate() {
        if b == b'\n' {
            cur += 1;
            if cur == line {
                return Some(i + 1);
            }
        }
    }
    None
}

/// libsepol's CIL lexer treats both `\r` and `\n` as newlines
/// (`cil_lexer.l`: `newline [\n\r]`). In CRLF files every line break
/// therefore advances its line counter twice, and diagnostics report lines
/// that do not match the conventional `\n`-based line numbers used by editors
/// and by the fixer. Convert a lexer line back to the conventional line
/// number for the file's bytes. LF-only files are unchanged.
pub fn lexer_line_to_standard(bytes: &[u8], line: u32) -> u32 {
    if line <= 1 || !bytes.contains(&b'\r') {
        return line;
    }
    let mut cur = 1u32;
    for (i, &b) in bytes.iter().enumerate() {
        if b == b'\n' || b == b'\r' {
            cur += 1;
            if cur == line {
                let start = i + 1;
                return 1 + bytes[..start].iter().filter(|&&b| b == b'\n').count() as u32;
            }
        }
    }
    // The reported line lies past EOF (e.g. a diagnostic at a trailing
    // newline): fall back to the standard line count.
    1 + bytes.iter().filter(|&&b| b == b'\n').count() as u32
}

fn byte_to_line(bytes: &[u8], pos: usize) -> u32 {
    1 + bytes[..pos.min(bytes.len())]
        .iter()
        .filter(|&&b| b == b'\n')
        .count() as u32
}

/// Find the top-level form that starts at or contains `line` (1-based).
/// Returns `None` if the line has no top-level opening paren or lies outside
/// any complete form.
pub fn form_at_line(bytes: &[u8], line: u32) -> Option<Form> {
    let pos = line_to_byte(bytes, line)?;
    let forms = scan_forms(bytes);
    // A form "contains" the line if line_start <= pos < line_end.
    forms
        .into_iter()
        .find(|f| f.line_start <= pos && pos < f.line_end)
}

/// True when the whole form can be commented out line-by-line without
/// touching unrelated code:
/// * nothing but whitespace precedes the form on its first line;
/// * nothing but whitespace or a `;` comment follows it on its last line;
/// * no other top-level form shares any line with it.
///
/// Multi-form lines are deliberately rejected (the ТЗ allows marking those as
/// non-fixable instead of guessing which form to disable).
pub fn form_is_commentable(bytes: &[u8], form: &Form) -> bool {
    let before_start = &bytes[form.line_start..form.start.min(bytes.len())];
    if !before_start.iter().all(|b| b.is_ascii_whitespace()) {
        return false;
    }
    // Check what follows the closing `)` on its last line.
    let line_end = bytes[form.end.min(bytes.len())..]
        .iter()
        .position(|&b| b == b'\n')
        .map(|p| form.end + p)
        .unwrap_or(bytes.len());
    let after = &bytes[form.end.min(bytes.len())..line_end];
    let after_trim: &[u8] = {
        let start = after
            .iter()
            .position(|b| !b.is_ascii_whitespace() && *b != b'\r')
            .unwrap_or(after.len());
        &after[start..]
    };
    if !after_trim.is_empty() && !after_trim.starts_with(b";") {
        return false;
    }
    // No other top-level form may share a line with this form's span.
    !scan_forms(bytes).iter().any(|other| {
        (other.start != form.start || other.end != form.end)
            && other.first_line <= form.last_line
            && other.last_line >= form.first_line
    })
}

/// The single, safely commentable top-level form for `line`.
/// Macro definitions are rejected: a diagnostic inside a macro body points at
/// generated code, and disabling the whole macro would break every caller.
pub fn unique_commentable_form_at_line(bytes: &[u8], line: u32) -> Option<Form> {
    let form = form_at_line(bytes, line)?;
    if form.keyword == "macro" {
        return None;
    }
    form_is_commentable(bytes, &form).then_some(form)
}

/// All top-level forms, with spans and line ranges. Nested forms are skipped:
/// each top-level `(` starts one form, ending at the balanced `)`.
pub fn scan_forms(bytes: &[u8]) -> Vec<Form> {
    let tokens = tokenize(bytes);
    let mut forms = Vec::new();
    let mut depth = 0i64;
    let mut start: Option<usize> = None;
    let mut keyword: Option<String> = None;
    let mut expect_keyword = false;

    for (kind, tok_start, tok_end) in tokens {
        match kind {
            Tok::Comment => {}
            Tok::LParen => {
                if depth == 0 {
                    start = Some(tok_start);
                    expect_keyword = true;
                    keyword = None;
                } else if depth > 0 && keyword.is_none() && expect_keyword {
                    expect_keyword = false;
                }
                depth += 1;
            }
            Tok::RParen => {
                if depth > 0 {
                    depth -= 1;
                    if depth == 0 {
                        if let Some(s) = start.take() {
                            let (line_start, _) = line_bounds(bytes, s);
                            let (_, line_end) = line_bounds(bytes, tok_end.saturating_sub(1));
                            forms.push(Form {
                                start: s,
                                end: tok_end,
                                line_start,
                                line_end,
                                first_line: byte_to_line(bytes, s),
                                last_line: byte_to_line(bytes, tok_end.saturating_sub(1)),
                                keyword: keyword.take().unwrap_or_default(),
                            });
                        }
                        expect_keyword = false;
                    }
                }
            }
            Tok::Word | Tok::Quoted => {
                if depth == 1 && expect_keyword {
                    keyword =
                        Some(String::from_utf8_lossy(&bytes[tok_start..tok_end]).into_owned());
                    expect_keyword = false;
                } else if depth > 1 {
                    expect_keyword = false;
                }
            }
        }
    }
    forms
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paren_delta_ignores_strings_and_comments() {
        assert_eq!(paren_delta("(allow a b (file (read)))"), 0);
        assert_eq!(paren_delta("(allow a b (file (read))"), 1);
        assert_eq!(paren_delta("  ; comment ( ) ( ( ("), 0);
        assert_eq!(paren_delta("(type \"(\")  ; ())"), 0);
        assert_eq!(paren_delta("(type \"a\\\"(\")"), 0);
    }

    #[test]
    fn multiline_form_with_nested_parens_and_strings() {
        let src = b"; header\n(type foo)\n(allow foo bar\n  (file (read write \"x(y)\"))\n)\n(type baz)\n";
        let forms = scan_forms(src);
        assert_eq!(forms.len(), 3);
        assert_eq!(forms[0].keyword, "type");
        assert_eq!(forms[0].first_line, 2);
        assert_eq!(forms[0].last_line, 2);
        assert_eq!(forms[1].keyword, "allow");
        assert_eq!(forms[1].first_line, 3);
        assert_eq!(forms[1].last_line, 5);
        assert_eq!(forms[2].keyword, "type");
        assert_eq!(forms[2].first_line, 6);
    }

    #[test]
    fn form_at_line_finds_containing_form() {
        let src = b"(allow foo bar\n  (file (read))\n)\n(type x)\n";
        let f = form_at_line(src, 2).unwrap();
        assert_eq!(f.keyword, "allow");
        assert_eq!(f.start, 0);
        assert_eq!(f.first_line, 1);
        assert_eq!(f.last_line, 3);
    }

    #[test]
    fn multiple_forms_on_one_line_are_separate() {
        let src = b"(type a) (type b)\n";
        let forms = scan_forms(src);
        assert_eq!(forms.len(), 2);
        assert_eq!(forms[0].keyword, "type");
        assert_eq!(forms[1].keyword, "type");
    }

    #[test]
    fn multiline_form_is_commentable_and_shared_line_is_not() {
        let src = b"; header\n(allow foo bar\n  (file (read))\n)\n(type baz)\n";
        let form = unique_commentable_form_at_line(src, 2).unwrap();
        assert_eq!(form.first_line, 2);
        assert_eq!(form.last_line, 4);
        assert_eq!(form.keyword, "allow");
        let shared = b"(type a) (type b)\n";
        assert!(unique_commentable_form_at_line(shared, 1).is_none());
        let indented_shared = b"  (type a) (type b)\n";
        assert!(unique_commentable_form_at_line(indented_shared, 1).is_none());
    }

    #[test]
    fn macro_form_is_not_commentable() {
        let src = b"(macro bug ((type t))\n  (allow t missing_t (file (read))))\n";
        assert!(form_at_line(src, 2).is_some());
        assert!(unique_commentable_form_at_line(src, 2).is_none());
    }

    #[test]
    fn lexer_line_conversion_for_crlf() {
        let lf = b"line1\nline2\nline3\n";
        assert_eq!(lexer_line_to_standard(lf, 3), 3);
        let crlf = b"line1\r\nline2\r\nline3\r\n";
        // libsepol counts each \r and \n, so line 3 is reported as line 5.
        assert_eq!(lexer_line_to_standard(crlf, 5), 3);
        assert_eq!(lexer_line_to_standard(crlf, 3), 2);
        assert_eq!(lexer_line_to_standard(crlf, 1), 1);
        assert_eq!(lexer_line_to_standard(crlf, 7), 4);
    }
}
