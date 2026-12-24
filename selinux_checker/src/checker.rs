//! Full check pipeline: policy structure -> secilc -> neverallow (strict) ->
//! checkfc -> checkseapp -> precompiled policy freshness -> optional labels.
//!
//! The functions are synchronous. Progress is reported through an optional
//! [`Sender<Event>`]; the GUI layer is responsible for running them off the
//! UI thread.

use crate::discover;
use crate::models::*;
use crate::tools::{
    log_invocation, parse_checkfc_output, parse_checkseapp_output, parse_secilc_output,
    run_command, secilc_issues, Tools,
};
use anyhow::Result;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::mpsc::Sender;

/// Progress event sent during a check run.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Event {
    /// Stable stage id (`discover`, `secilc`, `neverallow`, `checkfc`,
    /// `checkseapp`, `precompiled`, `labels`, `done`).
    pub stage: String,
    /// Human-readable stage description.
    pub message: String,
    /// 0..=100.
    pub percent: u8,
}

/// Options for `check`.
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct Options {
    /// Override `secilc -c <version>`. When `None` the version comes from the
    /// Android profile in `profile.rs`.
    pub policy_ver: Option<u32>,
    /// Run neverallow checking (secilc without `-N`). Failures become errors.
    pub strict_neverallow: bool,
    /// Optional: compare file labels inside unpacked images against
    /// `file_contexts` (warning only).
    pub check_labels: bool,
}

fn emit(progress: &Option<Sender<Event>>, stage: &str, message: &str, percent: u8) {
    if let Some(tx) = progress {
        let _ = tx.send(Event {
            stage: stage.to_string(),
            message: message.to_string(),
            percent,
        });
    }
}

fn roots_map(ps: &PolicySet) -> BTreeMap<String, PathBuf> {
    ps.roots
        .iter()
        .map(|(p, path)| (p.as_str().to_ascii_lowercase(), path.clone()))
        .collect()
}

/// Run the full check.
pub fn check(
    ps: &PolicySet,
    tools: &Tools,
    opts: &Options,
    progress: Option<Sender<Event>>,
) -> Result<Report> {
    let mut report = Report {
        layout: ps.layout.clone(),
        policy_version: ps.platform_version,
        ..Default::default()
    };
    report.issues.extend(ps.issues.clone());

    if crate::tools::is_cancelled() {
        anyhow::bail!("cancelled");
    }

    emit(&progress, "discover", "Checking policy structure", 10);

    // Unsupported layouts never run tools: there is nothing valid to compile.
    if ps.layout == "unsupported" || !ps.split {
        emit(&progress, "done", "Done", 100);
        report.dedup();
        return Ok(report);
    }

    let version = opts.policy_ver.or(ps.platform_version).unwrap_or(30);
    report.policy_version = Some(version);
    let root_map = roots_map(ps);
    let tmp = tempfile::tempdir()?;
    let out_policy = tmp.path().join("sepolicy.bin");

    // ── CIL compilation (default init mode: -N, neverallow disabled) ────────
    emit(&progress, "secilc", "Compiling CIL policy", 30);
    check_cil(
        ps,
        tools,
        &root_map,
        version,
        opts,
        &out_policy,
        &mut report,
    )?;

    // ── checkfc against compiled policy ────────────────────────────────────
    if crate::tools::is_cancelled() {
        anyhow::bail!("cancelled");
    }
    if out_policy.is_file() {
        emit(&progress, "checkfc", "Checking context files", 55);
        check_contexts(ps, tools, &out_policy, &tmp, &mut report)?;
    } else {
        report.notes.push(
            "Context checks skipped: CIL policy did not compile, so checkfc has no policy to validate against."
                .into(),
        );
    }

    // ── checkseapp ─────────────────────────────────────────────────────────
    if crate::tools::is_cancelled() {
        anyhow::bail!("cancelled");
    }
    if out_policy.is_file() {
        emit(&progress, "checkseapp", "Checking seapp_contexts", 70);
        check_seapp(ps, tools, &out_policy, &mut report)?;
    }

    // ── precompiled policy freshness ───────────────────────────────────────
    if crate::tools::is_cancelled() {
        anyhow::bail!("cancelled");
    }
    emit(
        &progress,
        "precompiled",
        "Checking precompiled policy hashes",
        82,
    );
    check_precompiled(ps, &mut report);

    // ── optional: label check inside unpacked sections ─────────────────────
    if opts.check_labels {
        emit(&progress, "labels", "Checking file labels", 90);
        report.notes.push(
            "File-label check is not implemented for unpacked directory trees in this version."
                .into(),
        );
    }

    report.dedup();
    emit(&progress, "done", "Done", 100);
    Ok(report)
}

fn check_cil(
    ps: &PolicySet,
    tools: &Tools,
    root_map: &BTreeMap<String, PathBuf>,
    version: u32,
    opts: &Options,
    out_policy: &Path,
    report: &mut Report,
) -> Result<()> {
    if crate::tools::is_cancelled() {
        anyhow::bail!("cancelled");
    }
    let tmp_dir = out_policy.parent().unwrap_or(Path::new("."));
    let Some(secilc) = tools.secilc.as_ref() else {
        report.push(Issue::new(
            IssueCode::ToolMissing,
            Severity::Error,
            "secilc was not found. Install AOSP SELinux tools or point the tool directory at \
             out/host/linux-x86/bin.",
            false,
        ));
        return Ok(());
    };

    // Build the argument list in the exact init order. Files already exist
    // (discover only added existing ones), so pass them as absolute paths.
    let mut base_args: Vec<String> = vec![
        "-m".into(),
        "-M".into(),
        "true".into(),
        "-G".into(),
        "-N".into(),
        "-c".into(),
        version.to_string(),
    ];
    for f in &ps.cil_files {
        base_args.push(f.path.to_string_lossy().into_owned());
    }
    base_args.push("-o".into());
    base_args.push(out_policy.to_string_lossy().into_owned());
    base_args.push("-f".into());
    base_args.push("/dev/null".into());

    let (ok, output) = match run_command(secilc, &base_args) {
        Ok(v) => v,
        Err(e) => {
            if crate::tools::is_cancelled() {
                anyhow::bail!("cancelled");
            }
            report.push(Issue::new(
                IssueCode::ToolFailed,
                Severity::Error,
                format!("Failed to run secilc: {}", e),
                false,
            ));
            return Ok(());
        }
    };
    log_invocation(&mut report.log, "secilc", &base_args, ok, &output);

    let parsed = parse_secilc_output(&output);
    report
        .issues
        .extend(secilc_issues(&parsed, false, tmp_dir, root_map));

    if !ok && parsed.diagnostics.is_empty() {
        report.push(Issue::new(
            IssueCode::ToolFailed,
            Severity::Error,
            "secilc failed without a recognized diagnostic; see the raw log.",
            false,
        ));
    }

    // ── optional strict neverallow run (secilc without -N) ─────────────────
    if opts.strict_neverallow && ok {
        if crate::tools::is_cancelled() {
            anyhow::bail!("cancelled");
        }
        let mut strict_args: Vec<String> = Vec::new();
        let mut skip_next = false;
        for a in &base_args {
            if skip_next {
                skip_next = false;
                continue;
            }
            if a == "-N" {
                continue;
            }
            // Don't overwrite the good policy output with a neverallow failed run.
            if a == "-o" {
                strict_args.push(a.clone());
                skip_next = true;
                // replaced below: skip the path
                continue;
            }
            strict_args.push(a.clone());
        }
        // Insert strict output path after the -o we kept.
        let strict_out = out_policy.with_file_name("sepolicy.strict.bin");
        if let Some(pos) = strict_args.iter().rposition(|a| a == "-o") {
            strict_args.insert(pos + 1, strict_out.to_string_lossy().into_owned());
        } else {
            strict_args.push("-o".into());
            strict_args.push(strict_out.to_string_lossy().into_owned());
        }
        let (s_ok, s_output) = match run_command(secilc, &strict_args) {
            Ok(v) => v,
            Err(e) => {
                if crate::tools::is_cancelled() {
                    anyhow::bail!("cancelled");
                }
                report.push(Issue::new(
                    IssueCode::ToolFailed,
                    Severity::Error,
                    format!("Failed to run secilc (strict neverallow): {}", e),
                    false,
                ));
                return Ok(());
            }
        };
        log_invocation(
            &mut report.log,
            "secilc (strict neverallow)",
            &strict_args,
            s_ok,
            &s_output,
        );
        let s_parsed = parse_secilc_output(&s_output);
        let s_issues = secilc_issues(&s_parsed, true, tmp_dir, root_map);
        report.issues.extend(s_issues);
        if !s_ok && s_parsed.diagnostics.is_empty() && !s_parsed.neverallow_failure {
            report.push(Issue::new(
                IssueCode::ToolFailed,
                Severity::Error,
                "secilc neverallow run failed without a recognized diagnostic; see the raw log.",
                false,
            ));
        }
    }
    Ok(())
}

fn check_contexts(
    ps: &PolicySet,
    tools: &Tools,
    policy: &Path,
    tmp: &tempfile::TempDir,
    report: &mut Report,
) -> Result<()> {
    if ps.context_files.is_empty() {
        return Ok(());
    }
    let Some(checkfc) = tools.checkfc.as_ref() else {
        report.push(Issue::new(
            IssueCode::ToolMissing,
            Severity::Error,
            "checkfc was not found; context files (*_contexts) cannot be validated.",
            false,
        ));
        return Ok(());
    };

    // Prepare a work copy of each context file with UTF-8 lossy decoding.
    // checkfc expects ASCII; the lossy copy also guarantees a readable path.
    let work = tmp.path().join("contexts");
    let _ = fs::create_dir_all(&work);

    for cf in &ps.context_files {
        if crate::tools::is_cancelled() {
            anyhow::bail!("cancelled");
        }
        let Some(stem) = cf.file.path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let safe = format!("{}_{}", cf.file.part.as_str(), stem);
        let work_file = work.join(&safe);
        let bytes = match fs::read(&cf.file.path) {
            Ok(b) => b,
            Err(e) => {
                report.push(
                    Issue::new(
                        IssueCode::BadInput,
                        Severity::Error,
                        format!("Cannot read {}: {}", cf.file.rel_path, e),
                        false,
                    )
                    .with_location(
                        Some(&cf.file.path),
                        Some(cf.file.rel_path.clone()),
                        None,
                    ),
                );
                continue;
            }
        };
        let lossy = String::from_utf8_lossy(&bytes).into_owned();
        if fs::write(&work_file, lossy.as_bytes()).is_err() {
            continue;
        }

        let mut args: Vec<String> = Vec::new();
        if let Some(flag) = cf.kind.checkfc_flag() {
            args.push(flag.to_string());
        }
        args.push(policy.to_string_lossy().into_owned());
        args.push(work_file.to_string_lossy().into_owned());

        let (ok, output) = match run_command(checkfc, &args) {
            Ok(v) => v,
            Err(e) => {
                if crate::tools::is_cancelled() {
                    anyhow::bail!("cancelled");
                }
                report.push(Issue::new(
                    IssueCode::ToolFailed,
                    Severity::Error,
                    format!("Failed to run checkfc: {}", e),
                    false,
                ));
                return Ok(());
            }
        };
        log_invocation(
            &mut report.log,
            &format!("checkfc ({})", cf.kind.as_str()),
            &args,
            ok,
            &output,
        );

        // Real per-line diagnostics plus policy-level errors (e.g. a missing
        // attribute such as "fs_type" is not defined in this policy).
        let issues = parse_checkfc_output(&output, &cf.file.rel_path, Some(&cf.file.path));
        let had_diagnostics = !issues.is_empty();
        report.issues.extend(issues);
        if !ok
            && !had_diagnostics
            && !output.to_ascii_lowercase().contains("error")
            && !output.to_ascii_lowercase().contains("invalid")
            && !output.to_ascii_lowercase().contains("missing")
        {
            report.push(Issue::new(
                IssueCode::ToolFailed,
                Severity::Error,
                format!(
                    "checkfc exited with an error for {}; see the raw log.",
                    cf.file.rel_path
                ),
                false,
            ));
        }
    }
    Ok(())
}

fn check_seapp(ps: &PolicySet, tools: &Tools, policy: &Path, report: &mut Report) -> Result<()> {
    if ps.seapp_files.is_empty() {
        return Ok(());
    }
    let Some(checkseapp) = tools.checkseapp.as_ref() else {
        report.push(Issue::new(
            IssueCode::ToolMissing,
            Severity::Error,
            "checkseapp was not found; seapp_contexts cannot be validated.",
            false,
        ));
        return Ok(());
    };

    for sf in &ps.seapp_files {
        if crate::tools::is_cancelled() {
            anyhow::bail!("cancelled");
        }
        let mut args: Vec<String> = vec![
            "-p".into(),
            policy.to_string_lossy().into_owned(),
            "-o".into(),
            "/dev/null".into(),
        ];
        args.push(sf.path.to_string_lossy().into_owned());
        let (ok, output) = match run_command(checkseapp, &args) {
            Ok(v) => v,
            Err(e) => {
                if crate::tools::is_cancelled() {
                    anyhow::bail!("cancelled");
                }
                report.push(Issue::new(
                    IssueCode::ToolFailed,
                    Severity::Error,
                    format!("Failed to run checkseapp: {}", e),
                    false,
                ));
                return Ok(());
            }
        };
        log_invocation(&mut report.log, "checkseapp", &args, ok, &output);
        let issues = parse_checkseapp_output(&output, &sf.rel_path, Some(&sf.path));
        if !ok && issues.is_empty() {
            report.push(Issue::new(
                IssueCode::ToolFailed,
                Severity::Error,
                format!(
                    "checkseapp failed for {} without a recognized diagnostic; see the raw log.",
                    sf.rel_path
                ),
                false,
            ));
        }
        report.issues.extend(issues);
    }

    // mac_permissions.xml: well-formedness only (no cross-check tool in AOSP
    // is shipped with the policy binaries; malformed XML breaks boot).
    for mp in &ps.mac_permissions {
        if crate::tools::is_cancelled() {
            anyhow::bail!("cancelled");
        }
        if let Some(text) = discover::read_lossy(&mp.path) {
            let trimmed = text.trim_start();
            if !trimmed.starts_with("<?xml")
                && !trimmed.starts_with("<policy")
                && !trimmed.is_empty()
            {
                report.push(
                    Issue::new(
                        IssueCode::BadInput,
                        Severity::Warning,
                        format!("{} does not look like XML", mp.rel_path),
                        false,
                    )
                    .with_location(
                        Some(&mp.path),
                        Some(mp.rel_path.clone()),
                        Some(1),
                    ),
                );
            }
        }
    }
    Ok(())
}

/// First line of a text file, trimmed, without trailing newline.
fn first_line(path: &Path) -> Option<String> {
    let text = discover::read_lossy(path)?;
    text.lines().next().map(|l| l.trim().to_string())
}

/// AOSP `Android.bp` computes each hash as
/// `cat plat_sepolicy.cil plat_mapping_file | sha256sum | cut -d' ' -f1`.
fn sha256_of_files(files: &[&Path]) -> Option<String> {
    let mut hasher = Sha256::new();
    let mut any = false;
    for f in files {
        if let Ok(bytes) = fs::read(f) {
            any = true;
            hasher.update(&bytes);
        } else {
            return None;
        }
    }
    if !any {
        None
    } else {
        Some(hex::encode(hasher.finalize()))
    }
}

fn part_actual_hash(ps: &PolicySet, cil_role: &str, map_role: &str) -> Option<String> {
    let cil = ps.cil_files.iter().find(|f| f.role == cil_role)?;
    let map = ps.cil_files.iter().find(|f| f.role == map_role)?;
    sha256_of_files(&[&cil.path, &map.path])
}

/// Check precompiled policy freshness the way init does
/// (`FindPrecompiledSplitPolicy` in `system/core/init/selinux.cpp`):
///
/// * the actual hash sidecar (system/system_ext/product) and its matching
///   sidecar next to `precompiled_sepolicy` must either both exist or both be
///   absent;
/// * if both exist, their first lines must be non-empty and equal;
/// * additionally the actual sidecar must equal the real sha256 of
///   `*_sepolicy.cil` + its mapping file (catching edits made without
///   rebuilding the metadata).
///
/// A stale precompiled policy is a warning: init falls back to compiling from
/// CIL. The fixer deletes `precompiled_sepolicy` and its sidecars.
fn check_precompiled(ps: &PolicySet, report: &mut Report) {
    // `PolicySet` may be reused after a fix deleted the files; check the live
    // filesystem, not only the discovery snapshot.
    let Some(precompiled) = ps.precompiled.as_ref().filter(|p| p.path.is_file()) else {
        return;
    };
    let pre_name = precompiled
        .path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let pre_dir = precompiled.path.parent().unwrap_or(Path::new("."));

    let specs = [
        (
            "plat_sepolicy_and_mapping.sha256",
            "plat_sha",
            "platform",
            "plat_mapping",
        ),
        (
            "system_ext_sepolicy_and_mapping.sha256",
            "system_ext_sha",
            "system_ext",
            "system_ext_mapping",
        ),
        (
            "product_sepolicy_and_mapping.sha256",
            "product_sha",
            "product",
            "product_mapping",
        ),
    ];

    let mut reasons: Vec<String> = Vec::new();
    for (suffix, actual_role, cil_role, map_role) in specs {
        let actual = ps
            .platform_sha
            .iter()
            .find(|f| f.role == actual_role && f.path.is_file());
        let pre_path = pre_dir.join(format!("{}.{}", pre_name, suffix));
        let pre_exists = pre_path.is_file();
        // Both absent: init skips this pair, nothing to check.
        if actual.is_none() && !pre_exists {
            continue;
        }
        let pre_rel = format!("{}.{}", precompiled.rel_path, suffix);
        let Some(actual) = actual else {
            reasons.push(format!("{} exists but {} is missing", pre_rel, actual_role));
            continue;
        };
        if !pre_exists {
            reasons.push(format!(
                "{} is missing but {} exists",
                pre_rel, actual.rel_path
            ));
            continue;
        }
        let actual_val = first_line(&actual.path).unwrap_or_default();
        let pre_val = first_line(&pre_path).unwrap_or_default();
        if actual_val.is_empty() || actual_val != pre_val {
            reasons.push(format!(
                "{} ({}) and {} ({}) differ",
                actual.rel_path, actual_val, pre_rel, pre_val
            ));
        }
        if let Some(actual_hash) = part_actual_hash(ps, cil_role, map_role) {
            if actual_val.is_empty() || actual_val != actual_hash {
                reasons.push(format!(
                    "{} does not match the current policy hash {}",
                    actual.rel_path, actual_hash
                ));
            }
        }
    }

    if reasons.is_empty() {
        return;
    }
    report.push(
        Issue::new(
            IssueCode::PrecompiledStale,
            Severity::Warning,
            format!(
                "precompiled_sepolicy is stale: {}. init would ignore it and rebuild policy from CIL.",
                reasons.join("; ")
            ),
            true,
        )
        .with_location(
            Some(precompiled.path.as_path()),
            Some(precompiled.rel_path.clone()),
            None,
        )
        .with_hint(
            "Delete precompiled_sepolicy and its .sha256 sidecars; init will compile the policy itself.",
        ),
    );
}
