//! External SELinux tool wrappers (`secilc`, `checkfc`, `checkseapp`) and
//! output parsers.
//!
//! The parsers were written against real output captured from:
//!
//! * `secilc` (AOSP external/selinux `secilc.c`, 3.7) — see
//!   `tests/fixtures/golden/` for exact lines.
//! * `checkfc` and `checkseapp` (AOSP system/sepolicy `tools/`).
//!
//! `secilc` prints an optional explanatory line *before* the position line
//! (`Failed to resolve type: foo` / `Re-declaration of type a` followed by
//! `... at file.cil:123`). The parser keeps the pending subject and attaches
//! it to the next position line.

use crate::cil;
use crate::models::{Issue, IssueCode, Severity};
use regex::Regex;
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

thread_local! {
    static CANCEL_FLAG: RefCell<Option<Arc<AtomicBool>>> = const { RefCell::new(None) };
}

struct CancelGuard {
    previous: Option<Arc<AtomicBool>>,
}

impl Drop for CancelGuard {
    fn drop(&mut self) {
        CANCEL_FLAG.with(|cell| {
            cell.replace(self.previous.take());
        });
    }
}

/// Runs `f` with an external cancellation flag checked by [`run_command`]
/// and the long loops in the checker/fixer. The flag is shared with the
/// host application (for example a GUI Cancel button).
pub fn with_cancel_flag<T>(flag: Arc<AtomicBool>, f: impl FnOnce() -> T) -> T {
    let previous = CANCEL_FLAG.with(|cell| cell.replace(Some(flag)));
    let _guard = CancelGuard { previous };
    f()
}

/// True when the host asked to cancel the current operation.
pub fn is_cancelled() -> bool {
    CANCEL_FLAG.with(|cell| {
        cell.borrow()
            .as_ref()
            .map(|flag| flag.load(Ordering::SeqCst))
            .unwrap_or(false)
    })
}

fn cancelled_error() -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::Interrupted, "operation cancelled")
}

/// Locate an executable: explicit `dir` override first, then `PATH`.
pub fn find_tool(name: &str, dir: Option<&Path>) -> Option<PathBuf> {
    if let Some(dir) = dir {
        for candidate in tool_file_names(name) {
            let p = dir.join(candidate);
            if p.is_file() {
                return Some(p);
            }
        }
    }
    let path = std::env::var_os("PATH")?;
    for d in std::env::split_paths(&path) {
        for candidate in tool_file_names(name) {
            let p = d.join(candidate);
            if p.is_file() {
                return Some(p);
            }
        }
    }
    None
}

fn tool_file_names(name: &str) -> Vec<String> {
    if cfg!(windows) {
        vec![format!("{}.exe", name), name.to_string()]
    } else {
        vec![name.to_string()]
    }
}

/// Paths to the three tools (each optional — missing ones become
/// `ToolMissing` issues instead of panics).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Tools {
    pub secilc: Option<PathBuf>,
    pub checkfc: Option<PathBuf>,
    pub checkseapp: Option<PathBuf>,
    /// Optional: `fsck.erofs` / `debugfs` for the `check_labels` step.
    pub debugfs: Option<PathBuf>,
    pub fsck_erofs: Option<PathBuf>,
}

impl Tools {
    /// Resolve tools from an optional directory override, then `PATH`.
    pub fn from_env(tool_dir: Option<&Path>) -> Self {
        Tools {
            secilc: find_tool("secilc", tool_dir),
            checkfc: find_tool("checkfc", tool_dir),
            checkseapp: find_tool("checkseapp", tool_dir),
            debugfs: find_tool("debugfs", tool_dir),
            fsck_erofs: find_tool("fsck.erofs", tool_dir),
        }
    }

    /// Build a `Tools` from explicit paths (mostly for tests).
    pub fn explicit(
        secilc: impl Into<Option<PathBuf>>,
        checkfc: impl Into<Option<PathBuf>>,
        checkseapp: impl Into<Option<PathBuf>>,
    ) -> Self {
        Tools {
            secilc: secilc.into(),
            checkfc: checkfc.into(),
            checkseapp: checkseapp.into(),
            debugfs: None,
            fsck_erofs: None,
        }
    }
}

fn format_output(output: &std::process::Output) -> (bool, String) {
    let mut text = String::from_utf8_lossy(&output.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&output.stderr);
    if !stderr.is_empty() {
        if !text.is_empty() && !text.ends_with('\n') {
            text.push('\n');
        }
        text.push_str(&stderr);
    }
    (output.status.success(), text)
}

/// Run a command and return `(success, combined stdout+stderr)`.
///
/// When a cancellation flag is installed via [`with_cancel_flag`], the
/// child process is polled and killed on cancellation; the call then fails
/// with `io::ErrorKind::Interrupted`.
pub fn run_command(program: &Path, args: &[String]) -> std::io::Result<(bool, String)> {
    let flag = CANCEL_FLAG.with(|cell| cell.borrow().clone());
    let Some(flag) = flag else {
        let output = Command::new(program).args(args).output()?;
        return Ok(format_output(&output));
    };
    if flag.load(Ordering::SeqCst) {
        return Err(cancelled_error());
    }

    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let stdout = child.stdout.take().map(|mut pipe| {
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = pipe.read_to_end(&mut buf);
            buf
        })
    });
    let stderr = child.stderr.take().map(|mut pipe| {
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = pipe.read_to_end(&mut buf);
            buf
        })
    });

    let status = loop {
        if flag.load(Ordering::SeqCst) {
            let _ = child.kill();
            let _ = child.wait();
            return Err(cancelled_error());
        }
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => std::thread::sleep(Duration::from_millis(25)),
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(e);
            }
        }
    };

    let stdout = stdout.and_then(|h| h.join().ok()).unwrap_or_default();
    let stderr = stderr.and_then(|h| h.join().ok()).unwrap_or_default();
    let output = std::process::Output {
        status,
        stdout,
        stderr,
    };
    Ok(format_output(&output))
}

/// Append a tool invocation banner + raw output to a log string.
pub fn log_invocation(log: &mut String, tool: &str, args: &[String], ok: bool, output: &str) {
    log.push_str("$ ");
    log.push_str(tool);
    for a in args {
        log.push(' ');
        log.push_str(a);
    }
    log.push_str("  [exit=");
    log.push_str(if ok { "0" } else { "non-zero" });
    log.push_str("]\n");
    log.push_str(output);
    if !output.ends_with('\n') && !output.is_empty() {
        log.push('\n');
    }
    log.push('\n');
}

/// Convert an absolute path to the `<part>/<rel>` form used in issues when we
/// know which partition root it came from. Falls back to the file name.
pub fn display_rel(path: &Path, roots: &BTreeMap<String, PathBuf>) -> String {
    for (part, root) in roots {
        if let Ok(rel) = path.strip_prefix(root) {
            return format!("{}/{}", part, rel.to_string_lossy().replace('\\', "/"));
        }
    }
    path.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.to_string_lossy().into_owned())
}

// ─── secilc parsing ──────────────────────────────────────────────────────────

/// Parsed secilc diagnostic before conversion to `Issue`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SecilcDiagnostic {
    pub message: String,
    pub file: Option<String>,
    pub line: Option<u32>,
    /// Position of a rule in another file ("allow at t7.cil:33") when this
    /// diagnostic is a neverallow violation.
    pub allow_file: Option<String>,
    pub allow_line: Option<u32>,
}

/// Result of a secilc parse.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SecilcParse {
    pub diagnostics: Vec<SecilcDiagnostic>,
    /// True if the output has a neverallow failure marker.
    pub neverallow_failure: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SecilcKind {
    Unresolved,
    Redecl,
    Neverallow,
    Other,
}

/// Parse `secilc` stdout+stderr into structured diagnostics.
///
/// Real formats (from AOSP libsepol `cil_*` logs):
///   `Failed to resolve allow statement at vendor.cil:1`
///   `Failed to resolve typeattributeset statement at tiny.cil:39`
///   `Re-declaration of type a`
///   `Previous declaration of type at redecl.cil:1`
///   `Bad type declaration at redecl.cil:1`
///   `Open parenthesis without matching close at line 2 of syntax.cil`
///   `Close parenthesis without matching open at line 24 of plat.cil`
///   `Invalid syntax` + `Bad sidcontext declaration at plat.cil:20`
///   `neverallow check failed at na.cil:1` followed by `  allow at t7.cil:33`
///   `Bad levelrange` + `Bad context` + `Bad sidcontext declaration at ...`
///   `Failed to build AST` / `Failed to compile cildb: -1` (summary lines)
///
/// The parser keeps the most recent non-position line as the message
/// subject and attaches it to the next position line.
pub fn parse_secilc_output(output: &str) -> SecilcParse {
    let mut parsed = SecilcParse::default();
    let mut pending: Option<String> = None;

    // `... at <file>:<line>` — file may contain spaces? AOSP paths usually not,
    // but be permissive: capture up to the last colon before the digits.
    let at_re = Regex::new(r"^(.*?)\bat\s+(.+):(\d+)\s*$").expect("regex");
    // `... at line <N> of <file>` (parser parentheses diagnostics).
    let at_line_of_re = Regex::new(r"^(.*?)\bat line (\d+) of (.+?)\s*$").expect("regex");
    let allow_at_re = Regex::new(r"^\s*allow at\s+(.+):(\d+)\s*$").expect("regex");
    let neverallow_re = Regex::new(r"(?i)neverallow\s+check\s+failed").expect("regex");
    let redecl_re = Regex::new(r"(?i)re-declaration|previous declaration").expect("regex");
    let resolve_re = Regex::new(r"(?i)failed to resolve|unresolved|cannot resolve").expect("regex");
    let summary_re = Regex::new(
        r"(?i)^(failed to (build|compile|generate) (ast|cildb|binary|policydb|policy)|failure adding|secilc: )",
    )
    .expect("regex");
    // Lines inside a neverallow report (`  (neverallow ...)`, allow site,
    // `<root>`): attached already, never standalone diagnostics.
    let neverallow_body_re = Regex::new(r"^(\s|\(neverallow|allow at|<root>)").expect("regex");

    for raw in output.lines() {
        let line = raw.trim();
        if line.is_empty() {
            continue;
        }

        if let Some(c) = allow_at_re.captures(line) {
            // Part of a neverallow block: record the allow site on the last diag.
            if let Some(last) = parsed.diagnostics.last_mut() {
                if last.allow_file.is_none() {
                    last.allow_file = Some(c[1].trim().to_string());
                    last.allow_line = c[2].parse().ok();
                }
            }
            continue;
        }

        if let Some(c) = at_re.captures(line) {
            let subject = c[1].trim().trim_end_matches(" at").trim().to_string();
            if subject.is_empty() {
                continue;
            }
            let file = c[2].trim().to_string();
            let line_no = c[3].parse::<u32>().ok();
            let kind = classify_secilc_subject(&subject, pending.as_deref());
            let message = match pending.take() {
                Some(p) if !p.eq_ignore_ascii_case(&subject) => format!("{}: {}", p, subject),
                _ => subject,
            };
            if kind == SecilcKind::Neverallow {
                parsed.neverallow_failure = true;
            }
            parsed.diagnostics.push(SecilcDiagnostic {
                message,
                file: Some(file),
                line: line_no,
                allow_file: None,
                allow_line: None,
            });
            continue;
        }

        if let Some(c) = at_line_of_re.captures(line) {
            let subject = c[1].trim().to_string();
            let file = c[3].trim().to_string();
            let line_no = c[2].parse::<u32>().ok();
            let message = match pending.take() {
                Some(p) if !p.eq_ignore_ascii_case(&subject) => format!("{}: {}", p, subject),
                _ => subject,
            };
            parsed.diagnostics.push(SecilcDiagnostic {
                message,
                file: Some(file),
                line: line_no,
                allow_file: None,
                allow_line: None,
            });
            continue;
        }

        if summary_re.is_match(line) {
            // Summary lines carry no new information once the cause was parsed.
            continue;
        }

        if neverallow_re.is_match(line) {
            pending = None;
            continue;
        }
        if allow_at_re.is_match(line) || neverallow_body_re.is_match(line) {
            continue;
        }
        // Lines ending with "AST" (e.g. "Failed to resolve AST") are summary
        // lines, not subjects; skip them before the generic subject matching.
        if line.ends_with("AST") {
            continue;
        }
        if redecl_re.is_match(line) {
            pending = Some(line.to_string());
            continue;
        }
        if resolve_re.is_match(line) {
            pending = Some(line.to_string());
            continue;
        }
        // A bare subject without a position: remember it as context for the
        // next `at ...` line (e.g. "Invalid syntax", "Bad context").
        pending = Some(match pending {
            Some(prev) if prev != line => format!("{}: {}", prev, line),
            Some(prev) => prev,
            None => line.to_string(),
        });
    }

    // A trailing pending subject with no position (e.g. a summary-less error).
    if let Some(p) = pending {
        if !summary_re.is_match(&p)
            && !parsed
                .diagnostics
                .iter()
                .any(|d| d.message.contains(&p) || p.contains(&d.message))
        {
            parsed.diagnostics.push(SecilcDiagnostic {
                message: p,
                file: None,
                line: None,
                allow_file: None,
                allow_line: None,
            });
        }
    }

    parsed
}

fn classify_secilc_subject(subject: &str, pending: Option<&str>) -> SecilcKind {
    let combined = match pending {
        Some(p) => format!("{} {}", p, subject),
        None => subject.to_string(),
    };
    let lower = combined.to_ascii_lowercase();
    if lower.contains("neverallow") {
        SecilcKind::Neverallow
    } else if lower.contains("re-declaration") || lower.contains("previous declaration") {
        SecilcKind::Redecl
    } else if lower.contains("failed to resolve") || lower.contains("unresolved") {
        SecilcKind::Unresolved
    } else {
        SecilcKind::Other
    }
}

fn issue_code_for_secilc(d: &SecilcDiagnostic) -> IssueCode {
    let lower = d.message.to_ascii_lowercase();
    if lower.contains("neverallow") {
        IssueCode::Neverallow
    } else if lower.contains("re-declaration") || lower.contains("previous declaration") {
        IssueCode::CilRedecl
    } else if lower.contains("failed to resolve") || lower.contains("unresolved") {
        IssueCode::CilUnresolved
    } else if lower.contains("syntax")
        || lower.contains("parenthesis")
        || lower.contains("bad ") && lower.contains(" declaration")
    {
        IssueCode::CilSyntax
    } else {
        IssueCode::CilOther
    }
}

fn severity_for(code: IssueCode, strict: bool) -> Severity {
    match code {
        IssueCode::Neverallow if !strict => Severity::Warning,
        IssueCode::CilSyntax
        | IssueCode::CilUnresolved
        | IssueCode::CilRedecl
        | IssueCode::CilOther => Severity::Error,
        _ => Severity::Error,
    }
}

/// Convert parsed secilc diagnostics into issues. `roots` maps partition names
/// (lowercase) to host roots for resolving tool-reported file paths.
pub fn secilc_issues(
    diags: &SecilcParse,
    strict: bool,
    cwd: &Path,
    root_map: &BTreeMap<String, PathBuf>,
) -> Vec<Issue> {
    let mut out = Vec::new();
    for d in &diags.diagnostics {
        // Neverallow diagnostics only matter in strict mode (in default mode
        // secilc is run with -N and cannot report them).
        let code = issue_code_for_secilc(d);
        if code == IssueCode::Neverallow && !strict {
            continue;
        }
        let file = d.file.as_deref().map(|f| {
            let p = Path::new(f);
            if p.is_absolute() {
                p.to_path_buf()
            } else {
                cwd.join(p)
            }
        });
        let rel = file
            .as_deref()
            .map(|p| display_rel(p, root_map))
            .or_else(|| d.file.clone());
        let mut msg = d.message.clone();
        if let (Some(af), Some(al)) = (&d.allow_file, d.allow_line) {
            msg.push_str(&format!(" (allowed at {}:{})", af, al));
        }
        // libsepol counts `\r` as a newline too; map its reported line back
        // to the conventional line number when the file is CRLF.
        let mut line = d.line;
        let file_bytes = file.as_deref().and_then(|p| std::fs::read(p).ok());
        if let (Some(bytes), Some(raw_line)) = (file_bytes.as_deref(), line) {
            line = Some(cil::lexer_line_to_standard(bytes, raw_line));
        }
        // Only mark a form fixable when it can be safely isolated and
        // commented out. Macro bodies and forms sharing a line with other
        // forms are deliberately left for manual fixing.
        let fixable = matches!(code, IssueCode::CilUnresolved | IssueCode::CilRedecl)
            && match (file_bytes.as_deref(), line) {
                (Some(bytes), Some(l)) => cil::unique_commentable_form_at_line(bytes, l).is_some(),
                _ => false,
            };
        let mut issue = Issue::new(code, severity_for(code, strict), msg, fixable).with_location(
            file.as_deref(),
            rel,
            line,
        );
        if !fixable {
            issue.hint = Some(match code {
                IssueCode::CilSyntax => "Fix the CIL syntax manually.".into(),
                IssueCode::Neverallow => "Neverallow violations are not auto-fixed.".into(),
                IssueCode::CilOther => "Inspect the raw log for the full secilc output.".into(),
                IssueCode::CilUnresolved | IssueCode::CilRedecl => {
                    "Could not safely isolate the CIL form; fix it manually.".into()
                }
                _ => "".into(),
            });
            if issue.hint.as_deref() == Some("") {
                issue.hint = None;
            }
        }
        out.push(issue);
    }
    out
}

// ─── checkfc parsing ─────────────────────────────────────────────────────────

/// Parse `checkfc` output into `Issue`s. `rel_file` is the partition-relative
/// path of the context file being checked.
///
/// Real formats:
///   `Error: "fs_type" is not defined in this policy.`
///   `Error: type "foo" is not of set: "fs_type", "dev_type", "file_type"`
///   `libsepol.context_from_record: type X is not defined`
///   `<file>: line 1 has invalid context u:object_r:bogus_t:s0`
///   `<file>:  line 1 has invalid file type u:object_r:a:s0`
///   `<file>:  line 1 is missing fields`
///   `Error: could not load context file from <file>`
pub fn parse_checkfc_output(output: &str, rel_file: &str, abs_file: Option<&Path>) -> Vec<Issue> {
    let mut issues = Vec::new();
    let mut seen = std::collections::HashSet::new();

    let invalid_ctx_re =
        Regex::new(r"^.*?:\s*line\s+(\d+)\s+has invalid context\s+(.+?)\s*$").expect("regex");
    let invalid_type_re =
        Regex::new(r"^.*?:\s*line\s+(\d+)\s+has invalid (.+?)\s+(u:[^\s]+)\s*$").expect("regex");
    let missing_fields_re =
        Regex::new(r"^.*?:\s*line\s+(\d+)\s+is missing fields\s*$").expect("regex");
    let err_quoted_re = Regex::new(r#"^Error:\s*(.+)$"#).expect("regex");
    let line_err_re = Regex::new(r"^(.*?):\s*(\d+)\s+error due to:\s*(.+?)\s*$").expect("regex");

    for raw in output.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with("libsepol.") {
            continue;
        }
        if let Some(c) = invalid_ctx_re.captures(line) {
            let line_no = c[1].parse::<u32>().ok();
            let ctx = c[2].trim();
            let key = (rel_file.to_string(), line_no, ctx.to_string());
            if seen.insert(key) {
                issues.push(
                    Issue::new(
                        IssueCode::CtxInvalid,
                        Severity::Error,
                        format!("Invalid context: {}", ctx),
                        true,
                    )
                    .with_location(
                        abs_file,
                        Some(rel_file.to_string()),
                        line_no,
                    ),
                );
            }
            continue;
        }
        if let Some(c) = invalid_type_re.captures(line) {
            let line_no = c[1].parse::<u32>().ok();
            let what = c[2].trim();
            let ctx = c[3].trim();
            let key = (rel_file.to_string(), line_no, ctx.to_string());
            if seen.insert(key) {
                issues.push(
                    Issue::new(
                        IssueCode::CtxInvalid,
                        Severity::Error,
                        format!("Context {} is not a valid {}: wrong type set", ctx, what),
                        true,
                    )
                    .with_location(
                        abs_file,
                        Some(rel_file.to_string()),
                        line_no,
                    ),
                );
            }
            continue;
        }
        if let Some(c) = missing_fields_re.captures(line) {
            let line_no = c[1].parse::<u32>().ok();
            let key = (rel_file.to_string(), line_no, "missing fields".to_string());
            if seen.insert(key) {
                issues.push(
                    Issue::new(
                        IssueCode::CtxInvalid,
                        Severity::Error,
                        "Entry is missing fields (expected: key and context)".to_string(),
                        true,
                    )
                    .with_location(
                        abs_file,
                        Some(rel_file.to_string()),
                        line_no,
                    ),
                );
            }
            continue;
        }
        if let Some(c) = line_err_re.captures(line) {
            let line_no = c[2].parse::<u32>().ok();
            let err = c[3].trim().to_string();
            let key = (rel_file.to_string(), line_no, err.clone());
            if seen.insert(key) {
                issues.push(
                    Issue::new(IssueCode::CtxInvalid, Severity::Error, err, true).with_location(
                        abs_file,
                        Some(rel_file.to_string()),
                        line_no,
                    ),
                );
            }
            continue;
        }
        if let Some(c) = err_quoted_re.captures(line) {
            let msg = c[1].trim();
            // "could not load context file from X" is just the tool's summary
            // after the real diagnostics; skip it when we already have detail.
            if msg.starts_with("could not load context file") {
                continue;
            }
            // Policy-level missing attribute (a policy defect, not a context
            // line defect): report as a context-check failure without a line.
            if msg.contains("is not defined in this policy")
                || msg.contains("is not an attribute in this policy")
            {
                let key = (rel_file.to_string(), None, msg.to_string());
                if seen.insert(key) {
                    issues.push(
                        Issue::new(
                            IssueCode::CtxInvalid,
                            Severity::Error,
                            format!("{} (contexts check for {})", msg, rel_file),
                            false,
                        )
                        .with_location(abs_file, Some(rel_file.to_string()), None)
                        .with_hint(
                            "The policy lacks a required attribute; run secilc checks first.",
                        ),
                    );
                }
                continue;
            }
            // `Error: type "foo" is not of set: ...` etc: still a context issue
            // but without a line unless a following line gives one.
            if msg.contains("is not of set") || msg.starts_with("Could not") {
                let key = (rel_file.to_string(), None, msg.to_string());
                if seen.insert(key) {
                    issues.push(
                        Issue::new(
                            IssueCode::CtxInvalid,
                            Severity::Error,
                            msg.to_string(),
                            false,
                        )
                        .with_location(
                            abs_file,
                            Some(rel_file.to_string()),
                            None,
                        ),
                    );
                }
            }
        }
    }

    issues
}

// ─── checkseapp parsing ──────────────────────────────────────────────────────

/// Parse `checkseapp` output into issues.
///
/// Real formats:
///   `Error: Could not validate key "domain" for value "nope_t" on line: 1 in file: "seapp_bad": Expecting a valid SELinux type`
///   `Error: Could not validate`
///   `Error: Reading file: "seapp_bad" line: 1 name: "domain" value: "nope_t"`
///   `Error: Duplicate line detected in file: seapp_dup`
///   `Lines 1 and 2 match on all inputs!`
///   `Forbidden attribute coredomain assigned to domain "x" in File "f" on line 1`
pub fn parse_checkseapp_output(
    output: &str,
    rel_file: &str,
    abs_file: Option<&Path>,
) -> Vec<Issue> {
    let mut issues = Vec::new();
    let mut seen = std::collections::HashSet::new();

    let validate_re =
        Regex::new(r#"Could not validate key "([^"]+)" for value "([^"]+)" on line: (\d+) in file: "([^"]+)": (.+?)\s*$"#)
            .expect("regex");
    let reading_re =
        Regex::new(r#"Reading file: "([^"]+)" line: (\d+) name: "([^"]+)" value: "([^"]*)"\s*$"#)
            .expect("regex");
    let dup_re = Regex::new(r#"Duplicate line detected in file:\s*(.+?)\s*$"#).expect("regex");
    let dup_lines_re = Regex::new(r"Lines (\d+) and (\d+) match").expect("regex");
    let coredomain_re = Regex::new(
        r#"Forbidden attribute coredomain assigned to domain "([^"]+)" in File "([^"]+)" on line (\d+)"#,
    )
    .expect("regex");

    for raw in output.lines() {
        let line = raw.trim();
        if line.is_empty() {
            continue;
        }
        if let Some(c) = validate_re.captures(line) {
            let key_name = &c[1];
            let value = &c[2];
            let line_no = c[3].parse::<u32>().ok();
            let err = c[5].trim();
            let msg = format!("{}={}: {}", key_name, value, err);
            let k = (line_no, msg.clone());
            if seen.insert(k) {
                issues.push(
                    Issue::new(IssueCode::SeappInvalid, Severity::Error, msg, false)
                        .with_location(abs_file, Some(rel_file.to_string()), line_no)
                        .with_hint("Fix the seapp_contexts selector or the referenced type."),
                );
            }
            continue;
        }
        if let Some(c) = reading_re.captures(line) {
            // Summary repeat of a "Could not validate" line already reported;
            // only report when no validate line was captured for this line.
            let line_no = c[2].parse::<u32>().ok();
            let already = issues.iter().any(|i| i.line == line_no);
            if already {
                continue;
            }
            let msg = format!(
                "line {}: invalid {}={} in seapp_contexts",
                &c[2], &c[3], &c[4]
            );
            let k = (line_no, msg.clone());
            if seen.insert(k) {
                issues.push(
                    Issue::new(IssueCode::SeappInvalid, Severity::Error, msg, false).with_location(
                        abs_file,
                        Some(rel_file.to_string()),
                        line_no,
                    ),
                );
            }
            continue;
        }
        if let Some(c) = dup_re.captures(line) {
            let file = c[1].trim().to_string();
            let msg = format!("Duplicate seapp_contexts rule in {}", file);
            let k = (None, msg.clone());
            if seen.insert(k) {
                issues.push(
                    Issue::new(IssueCode::SeappInvalid, Severity::Error, msg, false)
                        .with_location(abs_file, Some(rel_file.to_string()), None)
                        .with_hint("Two lines match on all inputs; remove one of them."),
                );
            }
            continue;
        }
        if let Some(c) = coredomain_re.captures(line) {
            let line_no = c[3].parse::<u32>().ok();
            let msg = format!(
                "Forbidden attribute coredomain assigned to vendor domain \"{}\"",
                &c[1]
            );
            let k = (line_no, msg.clone());
            if seen.insert(k) {
                issues.push(
                    Issue::new(IssueCode::SeappInvalid, Severity::Error, msg, false).with_location(
                        abs_file,
                        Some(rel_file.to_string()),
                        line_no,
                    ),
                );
            }
            continue;
        }
        if dup_lines_re.is_match(line) {
            continue;
        }
        // Unrecognized "Error: ..." line: report so nothing is silently lost.
        if let Some(rest) = line.strip_prefix("Error:") {
            let rest = rest.trim();
            if rest == "Could not validate" || rest.starts_with("Reading file:") {
                continue;
            }
            let msg = format!("checkseapp: {}", rest);
            let k = (None, msg.clone());
            if seen.insert(k) {
                issues.push(
                    Issue::new(IssueCode::SeappInvalid, Severity::Error, msg, false).with_location(
                        abs_file,
                        Some(rel_file.to_string()),
                        None,
                    ),
                );
            }
        }
    }

    issues
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_unresolved_with_position() {
        let out = "Failed to resolve allow statement at vendor/etc/selinux/vendor_sepolicy.cil:1\n\
                   Failed to resolve AST\n\
                   Failed to compile cildb: -2\n";
        let p = parse_secilc_output(out);
        assert_eq!(p.diagnostics.len(), 1);
        let d = &p.diagnostics[0];
        assert_eq!(d.message, "Failed to resolve allow statement");
        assert_eq!(
            d.file.as_deref(),
            Some("vendor/etc/selinux/vendor_sepolicy.cil")
        );
        assert_eq!(d.line, Some(1));
        assert_eq!(issue_code_for_secilc(d), IssueCode::CilUnresolved);
    }

    #[test]
    fn parses_redeclaration_subject_and_position() {
        let out = "Re-declaration of type a\n\
                   Previous declaration of type at redecl.cil:1\n\
                   Bad type declaration at redecl.cil:1\n\
                   Failed to build AST\n\
                   Failed to compile cildb: -1\n";
        let p = parse_secilc_output(out);
        assert!(!p.diagnostics.is_empty());
        let first = &p.diagnostics[0];
        assert_eq!(first.file.as_deref(), Some("redecl.cil"));
        assert_eq!(first.line, Some(1));
        assert!(first.message.to_lowercase().contains("re-declaration"));
        assert_eq!(issue_code_for_secilc(first), IssueCode::CilRedecl);
    }

    #[test]
    fn parses_parenthesis_positions() {
        let out = "Close parenthesis without matching open at line 24 of plat.cil\n\
                   Failure adding plat.cil\n";
        let p = parse_secilc_output(out);
        assert_eq!(p.diagnostics.len(), 1);
        assert_eq!(p.diagnostics[0].file.as_deref(), Some("plat.cil"));
        assert_eq!(p.diagnostics[0].line, Some(24));
        assert_eq!(
            issue_code_for_secilc(&p.diagnostics[0]),
            IssueCode::CilSyntax
        );
    }

    #[test]
    fn parses_neverallow_block() {
        let out = "neverallow check failed at na.cil:1\n\
                   \x20 (neverallow a b (file (read)))\n\
                   \x20   <root>\n\
                   \x20   allow at t7.cil:33\n\
                   \x20     (allow a fs_type (file (read)))\n\n\
                   Failed to generate binary\n\
                   Failed to build policydb\n";
        let p = parse_secilc_output(out);
        assert!(p.neverallow_failure);
        let d = p
            .diagnostics
            .iter()
            .find(|d| d.file.as_deref() == Some("na.cil"))
            .unwrap();
        assert_eq!(d.line, Some(1));
        assert_eq!(d.allow_file.as_deref(), Some("t7.cil"));
        assert_eq!(d.allow_line, Some(33));
    }

    #[test]
    fn parses_checkfc_invalid_context_line() {
        let out = "libsepol.context_from_record: type bogus_t is not defined\n\
                   libsepol.context_from_record: could not create context structure\n\
                   bad_fc: line 1 has invalid context u:object_r:bogus_t:s0\n\
                   Error: could not load context file from bad_fc\n";
        let issues = parse_checkfc_output(out, "vendor/etc/selinux/file_contexts", None);
        assert_eq!(issues.len(), 1);
        assert_eq!(issues[0].code, IssueCode::CtxInvalid);
        assert_eq!(issues[0].line, Some(1));
        assert!(issues[0].message.contains("u:object_r:bogus_t:s0"));
        assert!(issues[0].fixable);
    }

    #[test]
    fn parses_checkfc_wrong_type_set() {
        let out = "bad_fc2:  line 1 has invalid file type u:object_r:a:s0\n\
                   Error: could not load context file from bad_fc2\n";
        let issues = parse_checkfc_output(out, "x", None);
        assert_eq!(issues.len(), 1);
        assert_eq!(issues[0].line, Some(1));
        assert!(issues[0].message.contains("not a valid file"));
    }

    #[test]
    fn parses_checkseapp_invalid_domain() {
        let out = "Error: Could not validate key \"domain\" for value \"nope_t\" on line: 1 in file: \"badseapp\": Expecting a valid SELinux type\n\
                   Error: Could not validate\n\
                   Error: Reading file: \"badseapp\" line: 1 name: \"domain\" value: \"nope_t\"\n";
        let issues = parse_checkseapp_output(out, "vendor/etc/selinux/seapp_contexts", None);
        assert_eq!(issues.len(), 1);
        assert_eq!(issues[0].code, IssueCode::SeappInvalid);
        assert_eq!(issues[0].line, Some(1));
        assert!(issues[0].message.contains("domain=nope_t"));
    }

    #[test]
    fn parses_checkseapp_duplicate() {
        let out = "Error: Duplicate line detected in file: seapp_dup\n\
                   Lines 1 and 2 match on all inputs!\n";
        let issues = parse_checkseapp_output(out, "x", None);
        assert_eq!(issues.len(), 1);
        assert!(issues[0].message.contains("Duplicate"));
    }

    // ── Golden files captured from the real AOSP tools (see fixtures/golden) ──

    #[test]
    fn golden_secilc_valid_is_clean() {
        let out = include_str!("../tests/fixtures/golden/secilc_valid.txt");
        assert!(parse_secilc_output(out).diagnostics.is_empty());
    }

    #[test]
    fn golden_secilc_unresolved() {
        let out = include_str!("../tests/fixtures/golden/secilc_unresolved.txt");
        let p = parse_secilc_output(out);
        assert_eq!(p.diagnostics.len(), 1);
        let d = &p.diagnostics[0];
        assert_eq!(
            d.file.as_deref(),
            Some("vendor/etc/selinux/vendor_sepolicy.cil")
        );
        assert_eq!(d.line, Some(3));
        assert_eq!(issue_code_for_secilc(d), IssueCode::CilUnresolved);
    }

    #[test]
    fn golden_secilc_unresolved_crlf_maps_line() {
        let out = include_str!("../tests/fixtures/golden/secilc_unresolved_crlf.txt");
        let p = parse_secilc_output(out);
        assert_eq!(p.diagnostics.len(), 1);
        let d = &p.diagnostics[0];
        // The raw tool reports 5 because libsepol counts \r and \n separately.
        assert_eq!(d.line, Some(5));
        let bytes = include_bytes!("../tests/fixtures/crlf/vendor/etc/selinux/vendor_sepolicy.cil");
        assert_eq!(cil::lexer_line_to_standard(bytes, 5), 3);
    }

    #[test]
    fn golden_secilc_redecl() {
        let out = include_str!("../tests/fixtures/golden/secilc_redecl.txt");
        let p = parse_secilc_output(out);
        let d = p
            .diagnostics
            .iter()
            .find(|d| issue_code_for_secilc(d) == IssueCode::CilRedecl)
            .expect("redecl diagnostic");
        assert_eq!(d.line, Some(3));
        assert!(d.message.to_lowercase().contains("re-declaration"));
        let diags = p
            .diagnostics
            .iter()
            .filter(|d| issue_code_for_secilc(d) == IssueCode::CilRedecl)
            .count();
        assert_eq!(diags, 1);
    }

    #[test]
    fn golden_secilc_syntax() {
        let out = include_str!("../tests/fixtures/golden/secilc_syntax.txt");
        let p = parse_secilc_output(out);
        assert_eq!(p.diagnostics.len(), 1);
        let d = &p.diagnostics[0];
        assert_eq!(
            d.file.as_deref(),
            Some("vendor/etc/selinux/vendor_sepolicy.cil")
        );
        assert_eq!(d.line, Some(4));
        assert_eq!(issue_code_for_secilc(d), IssueCode::CilSyntax);
    }

    #[test]
    fn golden_secilc_neverallow() {
        let out = include_str!("../tests/fixtures/golden/secilc_neverallow.txt");
        let p = parse_secilc_output(out);
        assert!(p.neverallow_failure);
        let d = p
            .diagnostics
            .iter()
            .find(|d| issue_code_for_secilc(d) == IssueCode::Neverallow)
            .unwrap();
        assert_eq!(
            d.file.as_deref(),
            Some("vendor/etc/selinux/vendor_sepolicy.cil")
        );
        assert_eq!(d.line, Some(3));
        assert_eq!(
            d.allow_file.as_deref(),
            Some("system/etc/selinux/plat_sepolicy.cil")
        );
        assert_eq!(d.allow_line, Some(41));
    }

    #[test]
    fn golden_checkfc_outputs() {
        let fc = include_str!("../tests/fixtures/golden/checkfc_file_contexts.txt");
        let issues = parse_checkfc_output(fc, "system/etc/selinux/file_contexts", None);
        assert_eq!(issues.len(), 1);
        assert_eq!(issues[0].code, IssueCode::CtxInvalid);
        assert_eq!(issues[0].line, Some(7));
        assert!(issues[0].fixable);

        let prop = include_str!("../tests/fixtures/golden/checkfc_property_contexts.txt");
        let issues = parse_checkfc_output(prop, "system/etc/selinux/property_contexts", None);
        assert_eq!(issues.len(), 1);
        assert_eq!(issues[0].line, Some(2));

        let hw = include_str!("../tests/fixtures/golden/checkfc_hwservice_contexts.txt");
        let issues = parse_checkfc_output(hw, "system/etc/selinux/hwservice_contexts", None);
        assert_eq!(issues.len(), 1);
        assert_eq!(issues[0].line, Some(2));
    }

    #[test]
    fn golden_checkseapp_output() {
        let out = include_str!("../tests/fixtures/golden/checkseapp_invalid.txt");
        let issues = parse_checkseapp_output(out, "vendor/etc/selinux/seapp_contexts", None);
        assert_eq!(issues.len(), 1);
        assert_eq!(issues[0].code, IssueCode::SeappInvalid);
        assert_eq!(issues[0].line, Some(3));
        assert!(issues[0].message.contains("domain=missing_t"));
    }
}
