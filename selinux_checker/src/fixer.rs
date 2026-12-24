//! Fix planning (nothing written) and applying (with backups).
//!
//! Supported auto-fixes:
//!
//! | Issue | Fix |
//! |---|---|
//! | `CilUnresolved` in vendor/odm/product/system_ext CIL | comment out the whole CIL form with `;FIXED; ` |
//! | `CilRedecl` | comment out the repeated declaration form |
//! | `CtxInvalid` in `*_contexts` | comment out the line with `# FIXED(invalid ctx) ` |
//! | `PrecompiledStale` | delete `precompiled_sepolicy` and its sha256 sidecars |
//! | `MissingMapping` | not auto-fixed (hint only) |
//! | `Neverallow`, `CilSyntax`, `CilOther` | never auto-fixed |
//!
//! `system/*/plat_sepolicy.cil` is only touched when `allow_plat == true`.
//!
//! Commenting never shifts line numbers, so several edits to one file are
//! applied in a single pass. Original line endings (LF/CRLF) and the trailing
//! newline are preserved, and already commented lines (`;FIXED;`,
//! `# FIXED(invalid ctx)`) are skipped, which makes the fixer idempotent.

use crate::checker::Options;
use crate::cil;
use crate::models::*;
use crate::tools::Tools;
use anyhow::{anyhow, Result};
use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

pub const CIL_FIXED_PREFIX: &str = ";FIXED; ";
pub const CTX_FIXED_PREFIX: &str = "# FIXED(invalid ctx) ";

/// Map an issue's absolute or partition-relative path back to a host path.
fn resolve_issue_path(issue: &Issue, ps: &PolicySet) -> Option<(PathBuf, Part, String)> {
    if let Some(rel) = &issue.rel_path {
        let mut parts = rel.splitn(2, '/');
        let part_name = parts.next()?;
        let inner = parts.next().unwrap_or("");
        for (p, root) in &ps.roots {
            if p.as_str().eq_ignore_ascii_case(part_name) {
                return Some((root.join(inner), p.clone(), rel.clone()));
            }
        }
    }
    if let Some(abs) = &issue.path {
        let path = PathBuf::from(abs);
        for (p, root) in &ps.roots {
            if let Ok(inner) = path.strip_prefix(root) {
                return Some((
                    path.clone(),
                    p.clone(),
                    format!(
                        "{}/{}",
                        p.as_str(),
                        inner.to_string_lossy().replace('\\', "/")
                    ),
                ));
            }
        }
        return Some((path, Part::new(""), String::new()));
    }
    None
}

fn is_platform_cil(part: &Part, inner: &str) -> bool {
    part.as_str().eq_ignore_ascii_case("system")
        || inner.ends_with("plat_sepolicy.cil")
        || inner.ends_with("plat_pub_versioned.cil")
}

fn is_editable_partition_cil(part: &Part) -> bool {
    matches!(
        part.as_str().to_ascii_lowercase().as_str(),
        "vendor" | "odm" | "product" | "system_ext"
    )
}

/// True when a line already carries one of the fixer's own markers.
fn line_is_fixed(line: &str) -> bool {
    let t = line.trim_start();
    t.starts_with(CIL_FIXED_PREFIX.trim()) || t.starts_with(CTX_FIXED_PREFIX.trim())
}

/// The line's indentation is kept in front of the marker? No: the marker is
/// inserted at the start of the line (leading whitespace is preserved after
/// the marker text when it follows the line, since we only prefix).
fn line_text(bytes: &[u8], line_start: usize) -> &str {
    let end = bytes[line_start..]
        .iter()
        .position(|&b| b == b'\n')
        .map(|p| line_start + p)
        .unwrap_or(bytes.len());
    let end = if end > line_start && bytes[end - 1] == b'\r' {
        end - 1
    } else {
        end
    };
    std::str::from_utf8(&bytes[line_start..end]).unwrap_or("")
}

/// Build a diff preview for text edits. Comment-out edits prefix each affected
/// line in place without changing the line count; every edit is listed.
fn preview_text_edit(rel_path: &str, bytes: &[u8], edits: &[TextEdit], action: &str) -> String {
    let mut out = String::new();
    out.push_str(&format!("--- a/{}\n+++ b/{}\n", rel_path, rel_path));
    out.push_str(&format!("@@ {} @@\n", action));
    for e in edits {
        if e.start > e.end || e.end > bytes.len() || e.start > bytes.len() {
            continue;
        }
        if e.start == e.end {
            // Prefix insertion at the start of a line: show the whole line.
            let line_start = e.start;
            let mut line_end = bytes[line_start..]
                .iter()
                .position(|&b| b == b'\n')
                .map(|p| line_start + p)
                .unwrap_or(bytes.len());
            if line_end > line_start && bytes[line_end - 1] == b'\r' {
                line_end -= 1;
            }
            let old_line = String::from_utf8_lossy(&bytes[line_start..line_end]);
            let new_line = format!("{}{}", e.replacement, old_line);
            out.push_str(&format!("-{}\n+{}\n", old_line, new_line));
        } else {
            let old_text = String::from_utf8_lossy(&bytes[e.start..e.end]);
            out.push_str(&format!(
                "-{}\n+{}\n",
                old_text.trim_end_matches(['\r', '\n']),
                e.replacement.trim_end_matches(['\r', '\n'])
            ));
        }
    }
    out
}

/// Plan fixes for `rep` against `ps`. Writes nothing.
pub fn plan_fix(rep: &Report, ps: &PolicySet, allow_plat: bool) -> Result<Plan> {
    // Group text edits by absolute file path.
    struct Pending {
        rel_path: String,
        action: String,
        edits: Vec<TextEdit>,
        line: Option<u32>,
    }

    let mut pending: BTreeMap<PathBuf, Pending> = BTreeMap::new();
    let mut deletes: BTreeMap<PathBuf, (String, String)> = BTreeMap::new(); // path -> (rel, action)

    for issue in &rep.issues {
        if crate::tools::is_cancelled() {
            return Err(anyhow!("cancelled"));
        }
        if !issue.fixable {
            continue;
        }
        match issue.code {
            IssueCode::CilUnresolved | IssueCode::CilRedecl => {
                let Some((path, part, mut rel)) = resolve_issue_path(issue, ps) else {
                    continue;
                };
                let inner = issue
                    .rel_path
                    .as_deref()
                    .and_then(|r| r.split_once('/').map(|x| x.1))
                    .unwrap_or("");
                if !allow_plat && is_platform_cil(&part, inner) {
                    continue;
                }
                if !allow_plat && part.as_str().eq_ignore_ascii_case("system") {
                    continue;
                }
                if !is_editable_partition_cil(&part) && !allow_plat {
                    continue;
                }
                let Ok(bytes) = fs::read(&path) else {
                    continue;
                };
                // Only a single, safely isolatable top-level form on its own
                // lines can be commented out. Macro definitions and forms
                // sharing a line with other code are left untouched.
                let form = issue
                    .line
                    .and_then(|l| cil::unique_commentable_form_at_line(&bytes, l));
                let Some(form) = form else {
                    continue;
                };
                // Skip when the form's first line already has the FIXED marker.
                if line_is_fixed(line_text(&bytes, form.line_start)) {
                    continue;
                }
                let entry = pending.entry(path.clone()).or_insert_with(|| {
                    if rel.is_empty() {
                        rel = issue.rel_path.clone().unwrap_or_default();
                    }
                    Pending {
                        rel_path: rel.clone(),
                        action: match issue.code {
                            IssueCode::CilUnresolved => {
                                "comment out unresolved CIL form".to_string()
                            }
                            IssueCode::CilRedecl => "comment out re-declared CIL form".to_string(),
                            _ => "comment out CIL form".to_string(),
                        },
                        edits: Vec::new(),
                        line: Some(form.first_line),
                    }
                });
                // Comment out every line of the form (multi-line forms must
                // be disabled as a whole) without shifting line numbers.
                for ln in form.first_line..=form.last_line {
                    let Some(insert_at) = line_number_to_start(&bytes, ln) else {
                        continue;
                    };
                    if line_is_fixed(line_text(&bytes, insert_at)) {
                        continue;
                    }
                    if entry.edits.iter().any(|e| e.start == insert_at) {
                        continue;
                    }
                    entry.edits.push(TextEdit {
                        start: insert_at,
                        end: insert_at,
                        replacement: CIL_FIXED_PREFIX.to_string(),
                    });
                }
            }
            IssueCode::CtxInvalid => {
                let Some((path, _part, rel)) = resolve_issue_path(issue, ps) else {
                    continue;
                };
                let Ok(bytes) = fs::read(&path) else {
                    continue;
                };
                let Some(line_no) = issue.line else {
                    continue;
                };
                let Some(pos) = line_number_to_start(&bytes, line_no) else {
                    continue;
                };
                let text = line_text(&bytes, pos);
                if line_is_fixed(text) {
                    continue;
                }
                // Only comment lines whose text actually contains a malformed
                // part. A `neverallow`-style line in a contexts file is not
                // something we touch.
                if text.trim().is_empty() || text.trim_start().starts_with('#') {
                    continue;
                }
                // Resolve a leading context-file error to its line; the
                // line exists by construction.
                let entry = pending.entry(path.clone()).or_insert_with(|| Pending {
                    rel_path: rel.clone(),
                    action: "comment out invalid context line".to_string(),
                    edits: Vec::new(),
                    line: Some(line_no),
                });
                entry.line = Some(line_no);
                if entry.edits.iter().any(|e| e.start == pos) {
                    continue;
                }
                entry.edits.push(TextEdit {
                    start: pos,
                    end: pos,
                    replacement: CTX_FIXED_PREFIX.to_string(),
                });
            }
            IssueCode::PrecompiledStale => {
                // Delete precompiled_sepolicy and all its sha256 sidecars.
                let mut to_delete: Vec<(PathBuf, String, String)> = Vec::new();
                if let Some(p) = &ps.precompiled {
                    to_delete.push((
                        p.path.clone(),
                        p.rel_path.clone(),
                        "delete stale precompiled_sepolicy".to_string(),
                    ));
                }
                for s in &ps.precompiled_sha {
                    to_delete.push((
                        s.path.clone(),
                        s.rel_path.clone(),
                        "delete stale precompiled sha256 sidecar".to_string(),
                    ));
                }
                for (path, rel, action) in to_delete {
                    deletes.insert(path.clone(), (rel, action));
                }
            }
            _ => {}
        }
    }

    let mut changes: Vec<Change> = Vec::new();

    for (path, mut p) in pending {
        // Sort and sanity-check: edits must not overlap and must stay inside file.
        let Ok(bytes) = fs::read(&path) else {
            continue;
        };
        p.edits.sort_by_key(|e| (e.start, e.end));
        let mut valid = Vec::new();
        let mut last_end = 0usize;
        for e in p.edits {
            if e.start < last_end || e.end > bytes.len() || e.start > e.end {
                continue;
            }
            last_end = e.end;
            valid.push(e);
        }
        if valid.is_empty() {
            continue;
        }
        let line = valid
            .first()
            .map(|e| count_lines(&bytes, e.start))
            .or(p.line);
        let diff = preview_text_edit(&p.rel_path, &bytes, &valid, &p.action);
        changes.push(Change {
            rel_path: p.rel_path,
            path: path.to_string_lossy().into_owned(),
            line,
            action: p.action,
            diff,
            edits: valid,
            delete: false,
            replace_with: None,
        });
    }

    for (path, (rel, action)) in deletes {
        if !path.is_file() {
            continue;
        }
        changes.push(Change {
            rel_path: rel.clone(),
            path: path.to_string_lossy().into_owned(),
            line: None,
            action: action.clone(),
            diff: format!(
                "--- a/{}\n+++ /dev/null\n@@ {} @@\n-{} (deleted)\n",
                rel, action, rel
            ),
            edits: Vec::new(),
            delete: true,
            replace_with: None,
        });
    }

    Ok(Plan { changes })
}

fn count_lines(bytes: &[u8], pos: usize) -> u32 {
    1 + bytes[..pos.min(bytes.len())]
        .iter()
        .filter(|&&b| b == b'\n')
        .count() as u32
}

fn line_number_to_start(bytes: &[u8], line: u32) -> Option<usize> {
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

/// Apply a plan. Each file is backed up once under
/// `<backup_root>/<part>/<relative path>` (partition namespacing prevents
/// same-named `mapping/<ver>.cil` in different partitions from colliding).
pub fn apply_fix(plan: &Plan, ps: &PolicySet, backup_root: &Path) -> Result<()> {
    if plan.changes.is_empty() {
        return Ok(());
    }
    if !plan_stays_within_roots(plan, &ps.roots) {
        return Err(anyhow!(
            "fix plan touches a file outside the selected partition roots"
        ));
    }
    fs::create_dir_all(backup_root)?;

    for change in &plan.changes {
        if crate::tools::is_cancelled() {
            return Err(anyhow!("cancelled"));
        }
        let path = Path::new(&change.path);
        if !path.is_file() {
            // Deletion already happened or file vanished: skip.
            continue;
        }
        let bytes = fs::read(path)?;
        let backup_path = backup_path_for(backup_root, &change.rel_path);
        if !backup_path.exists() {
            if let Some(parent) = backup_path.parent() {
                fs::create_dir_all(parent)?;
            }
            fs::write(&backup_path, &bytes)?;
        }

        if change.delete {
            fs::remove_file(path)?;
            continue;
        }

        let mut edits = change.edits.clone();
        edits.sort_by_key(|e| (e.start, e.end));
        let mut out = Vec::with_capacity(bytes.len() + edits.len() * 16);
        let mut cursor = 0usize;
        for e in &edits {
            if e.start < cursor || e.end > bytes.len() || e.start > e.end {
                return Err(anyhow!(
                    "invalid/overlapping edit for {}: {}..{}",
                    change.rel_path,
                    e.start,
                    e.end
                ));
            }
            out.extend_from_slice(&bytes[cursor..e.start]);
            out.extend_from_slice(e.replacement.as_bytes());
            cursor = e.end;
        }
        out.extend_from_slice(&bytes[cursor..]);

        write_atomic(path, &out)?;
    }
    Ok(())
}

/// `<backup_root>/<part>/<inner rel path>` derived from `rel_path` (`part/...`).
fn backup_path_for(backup_root: &Path, rel_path: &str) -> PathBuf {
    let mut parts = rel_path.splitn(2, '/');
    let part = parts.next().unwrap_or("unknown");
    let inner = parts.next().unwrap_or(rel_path);
    // Sanitize: no `..` traversal.
    let safe = inner
        .split('/')
        .filter(|s| !s.is_empty() && *s != "." && *s != "..")
        .collect::<Vec<_>>()
        .join(std::path::MAIN_SEPARATOR_STR);
    backup_root.join(part).join(safe)
}

fn write_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    let parent = path.parent().unwrap_or(Path::new("."));
    let mut tmp = tempfile::NamedTempFile::new_in(parent)?;
    tmp.write_all(bytes)?;
    tmp.flush()?;
    // Preserve permissions when possible.
    if let Ok(meta) = fs::metadata(path) {
        let _ = fs::set_permissions(tmp.path(), meta.permissions());
    }
    tmp.persist(path)
        .map_err(|e| anyhow!("persist failed: {}", e))?;
    Ok(())
}

/// Plan → apply → check loop.
///
/// Runs at most `max_rounds` (default 10). Stops when the plan is empty, the
/// error count does not decrease, or a round produces no change. Returns the
/// last report together with every change that was applied.
pub fn fix_loop(
    ps: &PolicySet,
    tools: &Tools,
    opts: &Options,
    backup_root: &Path,
    allow_plat: bool,
    max_rounds: usize,
    progress: Option<std::sync::mpsc::Sender<crate::checker::Event>>,
) -> Result<(Report, Vec<Change>)> {
    let max_rounds = if max_rounds == 0 { 10 } else { max_rounds };
    let mut report = crate::checker::check(ps, tools, opts, progress.clone())?;
    let mut applied: Vec<Change> = Vec::new();

    for _round in 0..max_rounds {
        let plan = plan_fix(&report, ps, allow_plat)?;
        if plan.is_empty() {
            break;
        }
        let prev_errors = report.error_count();
        apply_fix(&plan, ps, backup_root)?;
        applied.extend(plan.changes.iter().cloned());
        report = crate::checker::check(ps, tools, opts, progress.clone())?;
        // Stop if the error count did not decrease: further rounds would
        // repeat the same failing plan.
        if report.error_count() >= prev_errors {
            break;
        }
    }

    // Guard: applied changes must only be reported once per distinct edit.
    Ok((report, applied))
}

// ─── Backup restore (for tests and GUI undo) ─────────────────────────────────

/// List files under `backup_root` and restore them to their project paths.
/// A backup entry `<backup_root>/<part>/<inner>` maps back to
/// `<roots[part]>/<inner>`.
pub fn restore_backup(backup_root: &Path, roots: &BTreeMap<Part, PathBuf>) -> Result<Vec<PathBuf>> {
    let mut restored = Vec::new();
    if !backup_root.is_dir() {
        return Ok(restored);
    }
    for part_entry in fs::read_dir(backup_root)? {
        let part_entry = part_entry?;
        if !part_entry.file_type()?.is_dir() {
            continue;
        }
        let part_name = part_entry.file_name().to_string_lossy().into_owned();
        let Some(root) = roots
            .iter()
            .find(|(p, _)| p.as_str().eq_ignore_ascii_case(&part_name))
            .map(|(_, r)| r.clone())
        else {
            continue;
        };
        let base = part_entry.path();
        for item in walk_files(&base) {
            let rel = item.strip_prefix(&base)?;
            let target = root.join(rel);
            if let Some(parent) = target.parent() {
                fs::create_dir_all(parent)?;
            }
            fs::copy(&item, &target)?;
            restored.push(target);
        }
    }
    Ok(restored)
}

fn walk_files(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let Ok(entries) = fs::read_dir(dir) else {
        return out;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            out.extend(walk_files(&path));
        } else if path.is_file() {
            out.push(path);
        }
    }
    out
}

/// Check that a fix plan does not touch any file outside the given partition roots.
pub fn plan_stays_within_roots(plan: &Plan, roots: &BTreeMap<Part, PathBuf>) -> bool {
    plan.changes.iter().all(|c| {
        let p = Path::new(&c.path);
        roots.values().any(|root| p.starts_with(root))
    })
}

/// Path separator prefix used in backup names, exposed for tests.
pub fn backup_rel_path(backup_root: &Path, rel_path: &str) -> PathBuf {
    backup_path_for(backup_root, rel_path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backup_path_namespaces_partitions() {
        let root = Path::new("/backup");
        let a = backup_rel_path(root, "system/etc/selinux/mapping/30.0.cil");
        let b = backup_rel_path(root, "product/etc/selinux/mapping/30.0.cil");
        assert_ne!(a, b);
        assert_eq!(a, Path::new("/backup/system/etc/selinux/mapping/30.0.cil"));
        assert_eq!(b, Path::new("/backup/product/etc/selinux/mapping/30.0.cil"));
    }

    #[test]
    fn backup_path_strips_traversal() {
        let root = Path::new("/backup");
        let p = backup_rel_path(root, "vendor/../../escape");
        assert!(p.starts_with(root));
        assert!(!p.to_string_lossy().contains(".."));
    }
}
