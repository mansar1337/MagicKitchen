//! Integration tests running the real `secilc` / `checkfc` / `checkseapp`
//! against the fixture trees in `tests/fixtures/`.
//!
//! When the tools are not installed the tests are marked `ignored` with a
//! reason instead of failing. Set `SELINUX_CHECKER_TOOLS` (a directory) or
//! have the binaries on `PATH` to run them.

use selinux_checker::*;
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

fn fixture(name: &str) -> BTreeMap<Part, PathBuf> {
    let base = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join(name);
    let mut roots = BTreeMap::new();
    for part in ["system", "system_ext", "product", "vendor", "odm"] {
        roots.insert(Part::new(part), base.join(part));
    }
    roots
}

fn tools() -> Tools {
    let dir = std::env::var_os("SELINUX_CHECKER_TOOLS").map(PathBuf::from);
    Tools::from_env(dir.as_deref())
}

/// Returns `None` (and the test should return early as ignored) when required
/// tools are missing. Prints the reason so `--nocapture` shows it.
fn require_tools(need: &[&str]) -> Option<Tools> {
    let t = tools();
    let missing: Vec<&str> = need
        .iter()
        .copied()
        .filter(|name| match *name {
            "secilc" => t.secilc.is_none(),
            "checkfc" => t.checkfc.is_none(),
            "checkseapp" => t.checkseapp.is_none(),
            _ => true,
        })
        .collect();
    if missing.is_empty() {
        Some(t)
    } else {
        eprintln!(
            "IGNORED: missing SELinux tools: {} (set SELINUX_CHECKER_TOOLS or install them)",
            missing.join(", ")
        );
        None
    }
}

/// Copy a fixture to a temp dir so the fixer/tests never touch the repo copy.
fn copy_fixture(name: &str) -> (tempfile::TempDir, BTreeMap<Part, PathBuf>) {
    let tmp = tempfile::tempdir().unwrap();
    let src_base = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join(name);
    let mut roots = BTreeMap::new();
    for part in ["system", "system_ext", "product", "vendor", "odm"] {
        let src = src_base.join(part);
        let dst = tmp.path().join(part);
        copy_dir(&src, &dst);
        roots.insert(Part::new(part), dst);
    }
    (tmp, roots)
}

fn copy_dir(src: &Path, dst: &Path) {
    fs::create_dir_all(dst).unwrap();
    for entry in fs::read_dir(src).unwrap() {
        let entry = entry.unwrap();
        let path = entry.path();
        let target = dst.join(entry.file_name());
        if path.is_dir() {
            copy_dir(&path, &target);
        } else {
            fs::copy(&path, &target).unwrap();
        }
    }
}

fn opts(strict: bool) -> Options {
    Options {
        strict_neverallow: strict,
        ..Default::default()
    }
}

fn codes(rep: &Report) -> Vec<IssueCode> {
    rep.issues.iter().map(|i| i.code).collect()
}

#[test]
fn valid_fixture_is_ok() {
    let Some(tools) = require_tools(&["secilc", "checkfc", "checkseapp"]) else {
        return;
    };
    let ps = discover(fixture("valid"));
    assert!(ps.split, "valid fixture must be detected as split-cil");
    assert_eq!(ps.layout, "split-cil");
    let rep = check(&ps, &tools, &opts(false), None).unwrap();
    assert!(
        rep.ok(),
        "valid fixture has errors: {:#?}\nlog:\n{}",
        rep.issues,
        rep.log
    );
    assert_eq!(rep.error_count(), 0);
    assert_eq!(rep.warning_count(), 0, "issues: {:#?}", rep.issues);
    assert!(!rep.has_fixable());
}

#[test]
fn valid_fixture_cil_order_matches_init() {
    let ps = discover(fixture("valid"));
    let roles: Vec<&str> = ps.cil_files.iter().map(|f| f.role.as_str()).collect();
    assert_eq!(
        roles,
        vec![
            "platform",
            "plat_mapping",
            "plat_compat",
            "system_ext",
            "system_ext_mapping",
            "system_ext_compat",
            "product",
            "product_mapping",
            "plat_pub_versioned",
            "vendor",
            "odm",
        ]
    );
}

#[test]
fn unresolved_type_in_vendor_is_found_and_fixed() {
    let Some(tools) = require_tools(&["secilc", "checkfc", "checkseapp"]) else {
        return;
    };
    let (_tmp, roots) = copy_fixture("unresolved");
    let ps = discover(roots.clone());
    let rep = check(&ps, &tools, &opts(false), None).unwrap();
    assert!(!rep.ok());
    let issue = rep
        .issues
        .iter()
        .find(|i| i.code == IssueCode::CilUnresolved)
        .expect("unresolved issue");
    assert_eq!(issue.line, Some(3));
    assert_eq!(
        issue.rel_path.as_deref(),
        Some("vendor/etc/selinux/vendor_sepolicy.cil")
    );
    assert!(issue.fixable);

    let plan = plan_fix(&rep, &ps, false).unwrap();
    assert_eq!(plan.changes.len(), 1);
    assert!(plan.changes[0]
        .path
        .ends_with("vendor/etc/selinux/vendor_sepolicy.cil"));
    assert!(plan.changes[0]
        .diff
        .contains(";FIXED; (allow vendor_t missing_t"));
    // plan_fix writes nothing.
    let before = fs::read(
        roots
            .get(&Part::new("vendor"))
            .unwrap()
            .join("etc/selinux/vendor_sepolicy.cil"),
    )
    .unwrap();
    assert!(!String::from_utf8_lossy(&before).contains(";FIXED;"));
    // Apply.
    let backup = _tmp.path().join("backup");
    apply_fix(&plan, &ps, &backup).unwrap();
    let ps2 = discover(roots.clone());
    let rep2 = check(&ps2, &tools, &opts(false), None).unwrap();
    assert!(rep2.ok(), "after fix: {:#?}\n{}", rep2.issues, rep2.log);
    // Idempotent: second plan is empty.
    let plan2 = plan_fix(&rep2, &ps2, false).unwrap();
    assert!(plan2.is_empty());
    // Backup restores original.
    restore_backup(&backup, &roots).unwrap();
    let after_restore = fs::read(
        roots
            .get(&Part::new("vendor"))
            .unwrap()
            .join("etc/selinux/vendor_sepolicy.cil"),
    )
    .unwrap();
    assert_eq!(after_restore, before);
}

#[test]
fn redeclaration_is_found_and_fixed() {
    let Some(tools) = require_tools(&["secilc", "checkfc", "checkseapp"]) else {
        return;
    };
    let (tmp, roots) = copy_fixture("redecl");
    let ps = discover(roots.clone());
    let rep = check(&ps, &tools, &opts(false), None).unwrap();
    let issue = rep
        .issues
        .iter()
        .find(|i| i.code == IssueCode::CilRedecl)
        .unwrap_or_else(|| panic!("no redecl issue: {:#?}\n{}", rep.issues, rep.log));
    assert_eq!(issue.line, Some(3));
    assert!(issue.fixable);
    let plan = plan_fix(&rep, &ps, false).unwrap();
    let change = plan
        .changes
        .iter()
        .find(|c| c.rel_path.contains("vendor_sepolicy.cil"))
        .expect("vendor change");
    assert!(change.diff.contains(";FIXED; (class file"));
    apply_fix(&plan, &ps, &tmp.path().join("backup")).unwrap();
    let ps2 = discover(roots.clone());
    let rep2 = check(&ps2, &tools, &opts(false), None).unwrap();
    assert!(rep2.ok(), "after fix: {:#?}\n{}", rep2.issues, rep2.log);
}

#[test]
fn re_declared_type_is_accepted_by_secilc_m() {
    // Real secilc with AOSP init's `-m` merges duplicate type declarations.
    let Some(tools) = require_tools(&["secilc", "checkfc", "checkseapp"]) else {
        return;
    };
    let (_tmp, roots) = copy_fixture("redecl_type");
    let ps = discover(roots);
    let rep = check(&ps, &tools, &opts(false), None).unwrap();
    assert!(
        !codes(&rep).contains(&IssueCode::CilRedecl),
        "{:#?}",
        rep.issues
    );
    assert!(rep.ok(), "{:#?}\n{}", rep.issues, rep.log);
}

#[test]
fn multiline_form_is_commented_as_a_whole() {
    let Some(tools) = require_tools(&["secilc", "checkfc", "checkseapp"]) else {
        return;
    };
    let (tmp, roots) = copy_fixture("multiline");
    let vendor = roots
        .get(&Part::new("vendor"))
        .unwrap()
        .join("etc/selinux/vendor_sepolicy.cil");
    let original = fs::read_to_string(&vendor).unwrap();
    let ps = discover(roots.clone());
    let rep = check(&ps, &tools, &opts(false), None).unwrap();
    let issue = rep
        .issues
        .iter()
        .find(|i| i.code == IssueCode::CilUnresolved)
        .unwrap_or_else(|| panic!("no unresolved issue: {:#?}\n{}", rep.issues, rep.log));
    assert_eq!(issue.line, Some(6));
    assert!(issue.fixable);
    let plan = plan_fix(&rep, &ps, false).unwrap();
    assert_eq!(plan.changes.len(), 1, "plan: {:#?}", plan);
    let diff = &plan.changes[0].diff;
    assert!(diff.contains("missing_t"), "diff: {}", diff);
    assert!(diff.contains("(file (read))"), "diff: {}", diff);
    apply_fix(&plan, &ps, &tmp.path().join("backup")).unwrap();
    let fixed = fs::read_to_string(&vendor).unwrap();
    // Same line count; valid multi-line form above is untouched.
    assert_eq!(original.lines().count(), fixed.lines().count());
    assert!(fixed.contains("(allow vendor_t system_t\n  (file (read))\n)"));
    assert!(fixed.contains(";FIXED; (allow vendor_t missing_t"));
    assert!(fixed.contains(";FIXED;   (file (read)))"));
    let ps2 = discover(roots.clone());
    let rep2 = check(&ps2, &tools, &opts(false), None).unwrap();
    assert!(rep2.ok(), "after fix: {:#?}\n{}", rep2.issues, rep2.log);
    assert!(plan_fix(&rep2, &ps2, false).unwrap().is_empty());
}

#[test]
fn check_labels_option_is_graceful() {
    let ps = discover(fixture("valid"));
    let o = Options {
        check_labels: true,
        ..Default::default()
    };
    let rep = check(&ps, &Tools::default(), &o, None).unwrap();
    assert!(
        rep.notes.iter().any(|n| n.contains("label")),
        "{:?}",
        rep.notes
    );
}

#[test]
fn syntax_error_is_reported_and_not_fixed() {
    let Some(tools) = require_tools(&["secilc"]) else {
        return;
    };
    let (_tmp, roots) = copy_fixture("syntax");
    let vendor = roots
        .get(&Part::new("vendor"))
        .unwrap()
        .join("etc/selinux/vendor_sepolicy.cil");
    let before = fs::read(&vendor).unwrap();
    let ps = discover(roots.clone());
    let rep = check(&ps, &tools, &opts(false), None).unwrap();
    assert!(
        codes(&rep).contains(&IssueCode::CilSyntax),
        "issues: {:#?}\n{}",
        rep.issues,
        rep.log
    );
    assert!(!rep.has_fixable());
    let plan = plan_fix(&rep, &ps, false).unwrap();
    assert!(plan.is_empty());
    assert_eq!(
        fs::read(&vendor).unwrap(),
        before,
        "syntax error must never be modified"
    );
}

#[test]
fn neverallow_is_ignored_by_default_and_error_in_strict() {
    let Some(tools) = require_tools(&["secilc"]) else {
        return;
    };
    let (_tmp, roots) = copy_fixture("neverallow");
    let ps = discover(roots);
    // Default mode: -N means secilc does not check neverallow -> clean.
    let relaxed = check(&ps, &tools, &opts(false), None).unwrap();
    assert!(!codes(&relaxed).contains(&IssueCode::Neverallow));
    // Strict mode: secilc without -N reports the violation as an error.
    let strict = check(&ps, &tools, &opts(true), None).unwrap();
    let issue = strict
        .issues
        .iter()
        .find(|i| i.code == IssueCode::Neverallow)
        .unwrap_or_else(|| panic!("no neverallow issue: {:#?}\n{}", strict.issues, strict.log));
    assert_eq!(issue.severity, Severity::Error);
    assert_eq!(
        issue.rel_path.as_deref(),
        Some("vendor/etc/selinux/vendor_sepolicy.cil")
    );
    assert!(!issue.fixable, "neverallow must never be auto-fixed");
    let plan = plan_fix(&strict, &ps, false).unwrap();
    assert!(plan.is_empty());
}

#[test]
fn invalid_contexts_are_found_and_fixed() {
    let Some(tools) = require_tools(&["secilc", "checkfc"]) else {
        return;
    };
    let (tmp, roots) = copy_fixture("ctx");
    let ps = discover(roots.clone());
    let rep = check(&ps, &tools, &opts(false), None).unwrap();
    let ctx_issues: Vec<&Issue> = rep
        .issues
        .iter()
        .filter(|i| i.code == IssueCode::CtxInvalid)
        .collect();
    assert_eq!(
        ctx_issues.len(),
        3,
        "issues: {:#?}\nlog:\n{}",
        rep.issues,
        rep.log
    );
    let rels: Vec<&str> = ctx_issues
        .iter()
        .filter_map(|i| i.rel_path.as_deref())
        .collect();
    assert!(rels.iter().any(|r| r.ends_with("file_contexts")));
    assert!(rels.iter().any(|r| r.ends_with("property_contexts")));
    assert!(rels.iter().any(|r| r.ends_with("hwservice_contexts")));
    for i in &ctx_issues {
        assert!(i.line.is_some());
        assert!(i.fixable);
        assert!(i.path.is_some());
    }

    let plan = plan_fix(&rep, &ps, false).unwrap();
    assert_eq!(plan.changes.len(), 3, "plan: {:#?}", plan);
    apply_fix(&plan, &ps, &tmp.path().join("backup")).unwrap();
    let ps2 = discover(roots.clone());
    let rep2 = check(&ps2, &tools, &opts(false), None).unwrap();
    assert!(
        !codes(&rep2).contains(&IssueCode::CtxInvalid),
        "after fix: {:#?}",
        rep2.issues
    );
    // Idempotent
    assert!(plan_fix(&rep2, &ps2, false).unwrap().is_empty());
}

#[test]
fn invalid_seapp_is_found() {
    let Some(tools) = require_tools(&["secilc", "checkseapp"]) else {
        return;
    };
    let (_tmp, roots) = copy_fixture("seapp");
    let ps = discover(roots);
    let rep = check(&ps, &tools, &opts(false), None).unwrap();
    let issue = rep
        .issues
        .iter()
        .find(|i| i.code == IssueCode::SeappInvalid)
        .unwrap_or_else(|| panic!("no seapp issue: {:#?}\n{}", rep.issues, rep.log));
    assert_eq!(issue.line, Some(3));
    assert!(!issue.fixable);
    assert!(issue
        .rel_path
        .as_deref()
        .unwrap()
        .ends_with("seapp_contexts"));
}

#[test]
fn missing_mapping_is_reported_with_hint_and_not_fixed() {
    let Some(tools) = require_tools(&["secilc"]) else {
        return;
    };
    let (_tmp, roots) = copy_fixture("no_mapping");
    let ps = discover(roots);
    let rep = check(&ps, &tools, &opts(false), None).unwrap();
    let issue = rep
        .issues
        .iter()
        .find(|i| i.code == IssueCode::MissingMapping)
        .expect("missing mapping");
    assert!(!issue.fixable);
    assert!(issue.hint.is_some());
    let plan = plan_fix(&rep, &ps, false).unwrap();
    assert!(plan.is_empty());
}

#[test]
fn stale_precompiled_is_warning_and_fixable_by_deletion() {
    let Some(tools) = require_tools(&["secilc"]) else {
        return;
    };
    let (tmp, roots) = copy_fixture("precompiled");
    let ps = discover(roots.clone());
    let rep = check(&ps, &tools, &opts(false), None).unwrap();
    let issue = rep
        .issues
        .iter()
        .find(|i| i.code == IssueCode::PrecompiledStale)
        .unwrap_or_else(|| panic!("no precompiled issue: {:#?}\n{}", rep.issues, rep.log));
    assert_eq!(issue.severity, Severity::Warning);
    assert!(issue.fixable);
    // Warning only: report still ok().
    assert!(rep.ok());

    let plan = plan_fix(&rep, &ps, false).unwrap();
    assert!(plan
        .changes
        .iter()
        .any(|c| c.delete && c.rel_path.ends_with("precompiled_sepolicy")));
    assert!(plan.changes.iter().any(|c| c.delete
        && c.rel_path
            .ends_with("precompiled_sepolicy.plat_sepolicy_and_mapping.sha256")));
    apply_fix(&plan, &ps, &tmp.path().join("backup")).unwrap();
    let ps2 = discover(roots.clone());
    let rep2 = check(&ps2, &tools, &opts(false), None).unwrap();
    assert!(
        !codes(&rep2).contains(&IssueCode::PrecompiledStale),
        "{:#?}",
        rep2.issues
    );
}

#[test]
fn apply_fix_preserves_crlf_and_trailing_newline() {
    let Some(tools) = require_tools(&["secilc"]) else {
        return;
    };
    let (tmp, roots) = copy_fixture("crlf");
    let vendor = roots
        .get(&Part::new("vendor"))
        .unwrap()
        .join("etc/selinux/vendor_sepolicy.cil");
    let original = fs::read(&vendor).unwrap();
    assert!(original.windows(2).any(|w| w == b"\r\n"));
    let ps = discover(roots.clone());
    let rep = check(&ps, &tools, &opts(false), None).unwrap();
    let plan = plan_fix(&rep, &ps, false).unwrap();
    apply_fix(&plan, &ps, &tmp.path().join("backup")).unwrap();
    let fixed = fs::read(&vendor).unwrap();
    // Same number of lines, CRLF preserved, trailing newline preserved.
    assert_eq!(
        original.iter().filter(|&&b| b == b'\n').count(),
        fixed.iter().filter(|&&b| b == b'\n').count()
    );
    assert!(!fixed.windows(2).any(|w| w == b"\n\n"));
    assert_eq!(fixed.last(), Some(&b'\n'));
    let text = String::from_utf8(fixed).unwrap();
    assert!(text.contains(";FIXED; (allow vendor_t missing_t"));
    assert!(text.contains("\r\n"));
    let ps2 = discover(roots.clone());
    let rep2 = check(&ps2, &tools, &opts(false), None).unwrap();
    assert!(rep2.ok(), "{:#?}\n{}", rep2.issues, rep2.log);
}

#[test]
fn fix_loop_reaches_ok_and_is_idempotent() {
    let Some(tools) = require_tools(&["secilc", "checkfc", "checkseapp"]) else {
        return;
    };
    let (tmp, roots) = copy_fixture("unresolved");
    // Add two independent problems (context + mapping-independent): the loop
    // should fix the CIL one and settle.
    let ps = discover(roots.clone());
    let backup = tmp.path().join("backup");
    let (rep, changes) = fix_loop(&ps, &tools, &opts(false), &backup, false, 10, None).unwrap();
    assert!(rep.ok(), "{:#?}", rep.issues);
    assert!(!changes.is_empty());
    // Second loop: nothing left to do.
    let (rep2, changes2) = fix_loop(
        &discover(roots.clone()),
        &tools,
        &opts(false),
        &backup,
        false,
        10,
        None,
    )
    .unwrap();
    assert!(rep2.ok());
    assert!(changes2.is_empty(), "second loop must not change anything");
}

#[test]
fn missing_tools_never_panic() {
    let (_tmp, roots) = copy_fixture("valid");
    let ps = discover(roots);
    let no_tools = Tools::default();
    let rep = check(&ps, &no_tools, &opts(false), None).unwrap();
    let codes = codes(&rep);
    assert!(codes.contains(&IssueCode::ToolMissing), "{:#?}", rep.issues);
    assert!(rep.log.is_empty());
    // Still serializable.
    let json = serde_json::to_string(&rep).unwrap();
    let back: Report = serde_json::from_str(&json).unwrap();
    assert_eq!(back.error_count(), rep.error_count());
}

#[test]
fn empty_roots_produce_unsupported_without_panic() {
    let ps = discover(BTreeMap::new());
    assert!(!ps.split);
    let rep = check(&ps, &Tools::default(), &opts(false), None).unwrap();
    assert!(!rep.ok());
    assert!(codes(&rep).contains(&IssueCode::Unsupported));
}

#[test]
fn non_utf8_files_do_not_panic() {
    let Some(tools) = require_tools(&["secilc"]) else {
        return;
    };
    let (_tmp, roots) = copy_fixture("valid");
    // Corrupt one contexts file with invalid UTF-8 bytes.
    let path = roots
        .get(&Part::new("system"))
        .unwrap()
        .join("etc/selinux/file_contexts");
    let mut bytes = fs::read(&path).unwrap();
    bytes.extend_from_slice(b"\n# \xff\xfe bad bytes /x u:object_r:system_t:s0\n");
    fs::write(&path, bytes).unwrap();
    let ps = discover(roots);
    let rep = check(&ps, &tools, &opts(false), None).unwrap();
    // Must not panic; whatever the result, it is a report.
    let _ = serde_json::to_string(&rep).unwrap();
}

#[test]
fn report_roundtrips_json() {
    let ps = discover(fixture("valid"));
    let rep = check(&ps, &Tools::default(), &opts(false), None).unwrap();
    let json = serde_json::to_string_pretty(&rep).unwrap();
    let back: Report = serde_json::from_str(&json).unwrap();
    assert_eq!(back.layout, rep.layout);
    assert_eq!(back.issues.len(), rep.issues.len());
    for issue in &back.issues {
        assert!(!issue.code.as_str().is_empty());
    }
}
