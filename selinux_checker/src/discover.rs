//! Discovery of SELinux policy files inside unpacked partition roots.
//!
//! Ordering for `secilc` mirrors `system/core/init/selinux.cpp`
//! (`OpenSplitPolicy`, AOSP main / Android 10–16):
//!
//! ```text
//! plat_sepolicy.cil
//! mapping/<VER>.cil
//! mapping/<VER>.compat.cil            (optional)
//! system_ext_sepolicy.cil             (optional)
//! system_ext mapping/<VER>.cil        (optional)
//! system_ext mapping/<VER>.compat.cil (optional)
//! product_sepolicy.cil                (optional)
//! product mapping/<VER>.cil           (optional)
//! plat_pub_versioned.cil              (mandatory on vendor)
//! vendor_sepolicy.cil                 (mandatory on vendor)
//! odm_sepolicy.cil                    (optional)
//! plat_sepolicy_genfs_<ver>.cil       (optional, Android 15+)
//! ```

use crate::models::*;
use crate::profile;
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

/// Files under `etc/selinux` that identify a split-CIL tree.
const PLAT_CIL: &str = "etc/selinux/plat_sepolicy.cil";
const VENDOR_CIL: &str = "etc/selinux/vendor_sepolicy.cil";
const PLAT_PUB_VERSIONED: &str = "etc/selinux/plat_pub_versioned.cil";
const VERS_TXT: &str = "etc/selinux/plat_sepolicy_vers.txt";
const PRECOMPILED: &str = "etc/selinux/precompiled_sepolicy";

fn part_root<'a>(roots: &'a BTreeMap<Part, PathBuf>, name: &str) -> Option<&'a PathBuf> {
    roots
        .iter()
        .find(|(p, _)| p.as_str().eq_ignore_ascii_case(name))
        .map(|(_, path)| path)
}

fn part_name(roots: &BTreeMap<Part, PathBuf>, wanted: &str) -> Part {
    roots
        .keys()
        .find(|p| p.as_str().eq_ignore_ascii_case(wanted))
        .cloned()
        .unwrap_or_else(|| Part::new(wanted))
}

fn make_file(root: &Path, part: &Part, rel: &str, role: &str) -> Option<PolicyFile> {
    let path = root.join(rel);
    if path.is_file() {
        Some(PolicyFile {
            part: part.clone(),
            rel_path: format!("{}/{}", part.as_str(), rel),
            path,
            role: role.to_string(),
        })
    } else {
        None
    }
}

/// Memory-safe read with UTF-8 replacement: policy files are text but may
/// contain stray non-UTF-8 bytes.
pub fn read_lossy(path: &Path) -> Option<String> {
    fs::read(path)
        .ok()
        .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
}

fn infer_api(roots: &BTreeMap<Part, PathBuf>) -> Option<u32> {
    let candidates = ["system", "vendor", "odm", "product", "system_ext"];
    for part in candidates {
        let Some(root) = part_root(roots, part) else {
            continue;
        };
        for rel in [
            "build.prop",
            "system/build.prop",
            "etc/prop.default",
            "default.prop",
        ] {
            if let Some(text) = read_lossy(&root.join(rel)) {
                if let Some(api) = profile::parse_api_from_build_prop(&text) {
                    return Some(api);
                }
            }
        }
    }
    None
}

/// Classify a file name as one of the Android `*_contexts` kinds. Order of
/// checks is from most specific to most general so that
/// `hwservice_contexts` can never be mistaken for `service_contexts`.
pub fn classify_contexts_file(file_name: &str) -> Option<ContextKind> {
    let name = file_name.to_ascii_lowercase();
    if name == "file_contexts" || name.ends_with("_file_contexts") {
        return Some(ContextKind::File);
    }
    if name == "hwservice_contexts" || name.ends_with("_hwservice_contexts") {
        return Some(ContextKind::HwService);
    }
    if name == "vndservice_contexts" || name.ends_with("_vndservice_contexts") {
        return Some(ContextKind::VndService);
    }
    if name == "service_contexts" || name.ends_with("_service_contexts") {
        return Some(ContextKind::Service);
    }
    if name == "property_contexts" || name.ends_with("_property_contexts") {
        return Some(ContextKind::Property);
    }
    None
}

/// Sort key for context files: most specific kind first, then partition
/// (platform first line, vendor last), then name.
fn context_sort_key(c: &ContextFile) -> (u8, u8, String, String) {
    let kind_rank = match c.kind {
        ContextKind::HwService => 0,
        ContextKind::VndService => 1,
        ContextKind::Service => 2,
        ContextKind::Property => 3,
        ContextKind::File => 4,
    };
    let part_rank = match c.file.part.as_str().to_ascii_lowercase().as_str() {
        "system" => 0,
        "system_ext" => 1,
        "product" => 2,
        "vendor" => 3,
        "odm" => 4,
        _ => 5,
    };
    (
        kind_rank,
        part_rank,
        c.file.part.as_str().to_ascii_lowercase(),
        c.file.rel_path.clone(),
    )
}

fn scan_contexts_dir(
    roots: &BTreeMap<Part, PathBuf>,
    part_name_str: &str,
    dir_rel: &str,
    out: &mut Vec<ContextFile>,
) {
    let Some(root) = part_root(roots, part_name_str) else {
        return;
    };
    let part = part_name(roots, part_name_str);
    let dir = root.join(dir_rel);
    let Ok(entries) = fs::read_dir(&dir) else {
        return;
    };
    for entry in entries.flatten() {
        let is_file = entry.file_type().map(|t| t.is_file()).unwrap_or(false);
        if !is_file {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        let Some(kind) = classify_contexts_file(&name) else {
            continue;
        };
        let rel = format!("{}/{}", dir_rel, name);
        if let Some(file) = make_file(root, &part, &rel, kind.as_str()) {
            out.push(ContextFile { kind, file });
        }
    }
}

fn find_genfs_cil(roots: &BTreeMap<Part, PathBuf>, version: Option<u32>) -> Option<PolicyFile> {
    let root = part_root(roots, "system")?;
    let part = part_name(roots, "system");
    let dir = root.join("etc/selinux");
    let entries = fs::read_dir(&dir).ok()?;
    let mut candidates: Vec<(u32, String)> = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let Some(rest) = name.strip_prefix("plat_sepolicy_genfs_") else {
            continue;
        };
        let Some(num) = rest.strip_suffix(".cil") else {
            continue;
        };
        let Ok(ver) = num.parse::<u32>() else {
            continue;
        };
        // AOSP prefers the genfs version matching `get_genfs_labels_version()`
        // (from `genfs_labels_version.txt`), and skips it otherwise. Choose the
        // exact match when known, else the newest ≤ platform version.
        candidates.push((ver, name));
    }
    // Optional: choose the one matching genfs_labels_version.txt if present.
    let wanted = read_lossy(&dir.join("genfs_labels_version.txt"))
        .and_then(|t| t.lines().next().map(|s| s.trim().to_string()))
        .and_then(|s| s.parse::<u32>().ok());
    let chosen = if let Some(w) = wanted {
        candidates.iter().find(|(v, _)| *v == w).cloned()
    } else {
        // Without the metadata file AOSP skips genfs; stay conservative and
        // skip too, unless we can infer from platform version.
        version.and_then(|pv| {
            let max = pv.saturating_mul(10_000);
            candidates
                .iter()
                .filter(|(v, _)| *v <= max + 10_000)
                .max_by_key(|(v, _)| *v)
                .cloned()
        })
    };
    let (_, name) = chosen?;
    let rel = format!("etc/selinux/{}", name);
    let file = make_file(root, &part, &rel, "plat_genfs")?;
    Some(file)
}

/// Discover the policy set from partition roots.
///
/// Roots are matched by partition name case-insensitively (`system`,
/// `system_ext`, `product`, `vendor`, `odm`). Missing directories are not an
/// error by themselves: a device may not have `system_ext`/`product`/`odm`.
pub fn discover(roots: BTreeMap<Part, PathBuf>) -> PolicySet {
    let mut ps = PolicySet {
        roots,
        layout: "unknown".into(),
        ..Default::default()
    };
    let roots = &ps.roots;

    ps.android_api = infer_api(roots);
    let api = ps.android_api;
    let profile = match api {
        Some(a) => profile::profile_for_api(a),
        None => profile::PROFILE_ANDROID_14_PLUS,
    };
    if let Some(a) = api {
        if !profile.split {
            ps.layout = "unsupported".into();
            ps.platform_version = None;
            ps.split = false;
            ps.issues.push(
                Issue::new(
                    IssueCode::Unsupported,
                    Severity::Error,
                    format!(
                        "Android API {} (legacy Android 8/9 or non-SAR policy) is not supported. \
                         Only split-CIL Treble policy (Android 10+) can be checked.",
                        a
                    ),
                    false,
                )
                .with_hint("Use a device tree with /system/etc/selinux/plat_sepolicy.cil."),
            );
            return ps;
        }
    }

    let system = part_root(roots, "system");
    let vendor = part_root(roots, "vendor");
    let system_ext = part_root(roots, "system_ext");
    let product = part_root(roots, "product");
    let odm = part_root(roots, "odm");

    let plat_cil = system.and_then(|_| {
        make_file(
            system.unwrap(),
            &part_name(roots, "system"),
            PLAT_CIL,
            "platform",
        )
    });
    let vendor_cil = vendor.and_then(|_| {
        make_file(
            vendor.unwrap(),
            &part_name(roots, "vendor"),
            VENDOR_CIL,
            "vendor",
        )
    });
    let plat_pub = vendor.and_then(|_| {
        make_file(
            vendor.unwrap(),
            &part_name(roots, "vendor"),
            PLAT_PUB_VERSIONED,
            "plat_pub_versioned",
        )
    });

    // Legacy / monolithic layouts: a monolithic `/sepolicy` or `nonplat_sepolicy.cil`
    // means Android ≤9 or a non-SAR device. Report Unsupported rather than
    // pretending the split pipeline applies.
    let legacy_monolithic = roots.values().any(|root| {
        root.join("sepolicy").is_file() || root.join("etc/selinux/nonplat_sepolicy.cil").is_file()
    });

    if plat_cil.is_none() && vendor_cil.is_none() && legacy_monolithic {
        ps.layout = "unsupported".into();
        ps.platform_version = None;
        ps.split = false;
        ps.issues.push(
            Issue::new(
                IssueCode::Unsupported,
                Severity::Error,
                "Monolithic/legacy SELinux policy (Android 8/9 or non-SAR) is not supported. \
                 Only split-CIL Treble policy (Android 10+) can be checked.",
                false,
            )
            .with_hint("Use a device image with /system/etc/selinux/plat_sepolicy.cil."),
        );
        return ps;
    }

    if plat_cil.is_none() || vendor_cil.is_none() {
        // Not enough to run the split pipeline; report missing files and stop
        // after recording whatever context/seapp files exist.
        ps.layout = "split-cil".into();
        ps.platform_version = Some(profile.policy_version);
        ps.issues.push(
            Issue::new(
                IssueCode::Unsupported,
                Severity::Error,
                format!(
                    "This does not look like an Android 10+ split-SELinux tree \
                     (plat_sepolicy.cil: {}, vendor_sepolicy.cil: {}).",
                    if plat_cil.is_some() {
                        "found"
                    } else {
                        "missing"
                    },
                    if vendor_cil.is_some() {
                        "found"
                    } else {
                        "missing"
                    },
                ),
                false,
            )
            .with_hint("Select the system and vendor partitions of a split-SELinux device."),
        );
        scan_contexts_all(roots, &mut ps.context_files);
        ps.context_files.sort_by_key(context_sort_key);
        return ps;
    }

    ps.layout = "split-cil".into();
    ps.split = true;
    ps.platform_version = Some(profile.policy_version);
    if let Some(a) = api {
        ps.notes
            .push(format!("Android API {} -> profile {}", a, profile.name));
    } else {
        ps.notes.push(format!(
            "Android API not detected; using profile {}",
            profile.name
        ));
    }

    let plat = plat_cil.unwrap();
    let vend = vendor_cil.unwrap();

    // --- plat_sepolicy_vers.txt -------------------------------------------------
    let vers_txt = make_file(
        system.unwrap(),
        &part_name(roots, "system"),
        VERS_TXT,
        "plat_sepolicy_vers",
    )
    .or_else(|| {
        vendor.and_then(|v| {
            // `plat_sepolicy_vers.txt` is installed to vendor by AOSP; also
            // accept a copy under system for odd trees.
            make_file(
                v,
                &part_name(roots, "vendor"),
                VERS_TXT,
                "plat_sepolicy_vers",
            )
        })
    });
    let mapping_version = vers_txt
        .as_ref()
        .and_then(|f| read_lossy(&f.path))
        .and_then(|t| profile::parse_mapping_version(&t));

    if vers_txt.is_none() {
        ps.issues.push(
            Issue::new(
                IssueCode::MissingPolicyFile,
                Severity::Error,
                "plat_sepolicy_vers.txt is missing: init cannot determine the vendor mapping version.",
                false,
            )
            .with_hint("The vendor partition must ship etc/selinux/plat_sepolicy_vers.txt."),
        );
    } else if mapping_version.is_none() {
        ps.issues.push(
            Issue::new(
                IssueCode::MissingPolicyFile,
                Severity::Error,
                "plat_sepolicy_vers.txt is empty: init cannot determine the vendor mapping version.",
                false,
            )
            .with_location(
                vers_txt.as_ref().map(|f| f.path.as_path()),
                vers_txt.as_ref().map(|f| f.rel_path.clone()),
                Some(1),
            ),
        );
    }
    ps.vendor_mapping_version = mapping_version.clone();

    // --- mapping files ----------------------------------------------------------
    // `plat_sepolicy.cil` is followed by `mapping/<VER>.cil` and optional
    // `<VER>.compat.cil` under system/etc/selinux.
    let mut cil_files: Vec<PolicyFile> = Vec::new();
    cil_files.push(plat);

    if let Some(ver) = mapping_version.as_deref() {
        let plat_mapping_rel = format!("etc/selinux/mapping/{}.cil", ver);
        let plat_compat_rel = format!("etc/selinux/mapping/{}.compat.cil", ver);
        let part = part_name(roots, "system");
        let root = system.unwrap();

        match make_file(root, &part, &plat_mapping_rel, "plat_mapping") {
            Some(f) => cil_files.push(f),
            None => ps.issues.push(
                Issue::new(
                    IssueCode::MissingMapping,
                    Severity::Error,
                    format!(
                        "mapping/{}.cil is missing from system/etc/selinux: init cannot map \
                         vendor policy to the platform policy.",
                        ver
                    ),
                    false,
                )
                .with_hint("Take the mapping file from a donor GSI of the same Android version."),
            ),
        }
        if let Some(f) = make_file(root, &part, &plat_compat_rel, "plat_compat") {
            cil_files.push(f);
        }

        // system_ext / product policy + mappings (order from init).
        if let Some(se_root) = system_ext {
            let part = part_name(roots, "system_ext");
            if let Some(f) = make_file(
                se_root,
                &part,
                "etc/selinux/system_ext_sepolicy.cil",
                "system_ext",
            ) {
                cil_files.push(f);
            }
            let map_rel = format!("etc/selinux/mapping/{}.cil", ver);
            if let Some(f) = make_file(se_root, &part, &map_rel, "system_ext_mapping") {
                cil_files.push(f);
            }
            let compat_rel = format!("etc/selinux/mapping/{}.compat.cil", ver);
            if let Some(f) = make_file(se_root, &part, &compat_rel, "system_ext_compat") {
                cil_files.push(f);
            }
        }
        if let Some(p_root) = product {
            let part = part_name(roots, "product");
            if let Some(f) = make_file(p_root, &part, "etc/selinux/product_sepolicy.cil", "product")
            {
                cil_files.push(f);
            }
            let map_rel = format!("etc/selinux/mapping/{}.cil", ver);
            if let Some(f) = make_file(p_root, &part, &map_rel, "product_mapping") {
                cil_files.push(f);
            }
        }
    }

    // --- vendor-side CIL files ---------------------------------------------------
    match plat_pub {
        Some(f) => cil_files.push(f),
        None => ps.issues.push(
            Issue::new(
                IssueCode::MissingVendorPolicy,
                Severity::Error,
                "vendor/etc/selinux/plat_pub_versioned.cil is missing: init refuses to \
                 compile split policy without it.",
                false,
            )
            .with_hint("Copy plat_pub_versioned.cil from the vendor image / a matching GSI."),
        ),
    }
    cil_files.push(vend);

    if let Some(o_root) = odm {
        let part = part_name(roots, "odm");
        if let Some(f) = make_file(o_root, &part, "etc/selinux/odm_sepolicy.cil", "odm") {
            cil_files.push(f);
        }
    }
    if let Some(f) = find_genfs_cil(roots, Some(profile.policy_version)) {
        cil_files.push(f);
    }

    ps.cil_files = cil_files;

    // --- context files -----------------------------------------------------------
    scan_contexts_all(roots, &mut ps.context_files);
    ps.context_files.sort_by_key(context_sort_key);

    // --- seapp_contexts ----------------------------------------------------------
    ps.seapp_files = collect_seapp(roots);

    // --- mac_permissions.xml -----------------------------------------------------
    ps.mac_permissions = collect_mac_permissions(roots);

    // --- precompiled policy + sha256 sidecars ------------------------------------
    let precompiled = find_precompiled(roots);
    if let Some(pf) = &precompiled {
        ps.precompiled = Some(pf.clone());
        ps.precompiled_sha = find_precompiled_sha(roots, &pf.path);
    }
    ps.platform_sha = find_platform_sha(roots);

    ps
}

fn scan_contexts_all(roots: &BTreeMap<Part, PathBuf>, out: &mut Vec<ContextFile>) {
    for part in ["system", "system_ext", "product", "vendor", "odm"] {
        // Contexts live directly under etc/selinux in modern trees, and in
        // some older ones under etc/selinux/<variant>. Scan the dir itself.
        scan_contexts_dir(roots, part, "etc/selinux", out);
    }
}

fn collect_seapp(roots: &BTreeMap<Part, PathBuf>) -> Vec<PolicyFile> {
    // Devices use `plat_seapp_contexts`, `vendor_seapp_contexts`, … while
    // minimal trees/fixtures use plain `seapp_contexts`.
    let mut out = Vec::new();
    for part in ["system", "system_ext", "product", "vendor", "odm"] {
        let Some(root) = part_root(roots, part) else {
            continue;
        };
        let dir = root.join("etc/selinux");
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        let mut names: Vec<String> = entries
            .flatten()
            .filter(|e| e.file_type().map(|t| t.is_file()).unwrap_or(false))
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n == "seapp_contexts" || n.ends_with("_seapp_contexts"))
            .collect();
        names.sort();
        let part_obj = part_name(roots, part);
        for name in names {
            let rel = format!("etc/selinux/{}", name);
            if let Some(f) = make_file(root, &part_obj, &rel, "seapp_contexts") {
                out.push(f);
            }
        }
    }
    out
}

fn collect_mac_permissions(roots: &BTreeMap<Part, PathBuf>) -> Vec<PolicyFile> {
    let mut out = Vec::new();
    for part in ["system", "system_ext", "product", "vendor", "odm"] {
        let Some(root) = part_root(roots, part) else {
            continue;
        };
        let dir = root.join("etc/selinux");
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        let mut names: Vec<String> = entries
            .flatten()
            .filter(|e| e.file_type().map(|t| t.is_file()).unwrap_or(false))
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n == "mac_permissions.xml" || n.ends_with("_mac_permissions.xml"))
            .collect();
        names.sort();
        let part_obj = part_name(roots, part);
        for name in names {
            let rel = format!("etc/selinux/{}", name);
            if let Some(f) = make_file(root, &part_obj, &rel, "mac_permissions") {
                out.push(f);
            }
        }
    }
    out
}

/// `precompiled_sepolicy` lives in `odm/etc/selinux` if present, otherwise
/// `vendor/etc/selinux` (AOSP `FindPrecompiledSplitPolicy`).
fn find_precompiled(roots: &BTreeMap<Part, PathBuf>) -> Option<PolicyFile> {
    for part in ["odm", "vendor"] {
        if let Some(root) = part_root(roots, part) {
            if let Some(f) = make_file(
                root,
                &part_name(roots, part),
                PRECOMPILED,
                "precompiled_sepolicy",
            ) {
                return Some(f);
            }
        }
    }
    None
}

/// Sidecars named `<precompiled>.plat_sepolicy_and_mapping.sha256`,
/// `.system_ext_sepolicy_and_mapping.sha256`,
/// `.product_sepolicy_and_mapping.sha256`.
fn find_precompiled_sha(roots: &BTreeMap<Part, PathBuf>, precompiled: &Path) -> Vec<PolicyFile> {
    let dir = precompiled.parent().unwrap_or(Path::new(""));
    let Some(part) = roots
        .iter()
        .find(|(_, root)| precompiled.starts_with(root))
        .map(|(p, _)| p.clone())
    else {
        return Vec::new();
    };
    let file_name = precompiled
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let mut out = Vec::new();
    for suffix in [
        "plat_sepolicy_and_mapping.sha256",
        "system_ext_sepolicy_and_mapping.sha256",
        "product_sepolicy_and_mapping.sha256",
    ] {
        let name = format!("{}.{}", file_name, suffix);
        if let Some(f) = make_file(dir, &part, &name, suffix) {
            // make_file joins `dir/rel`; here dir already contains the etc path.
            // Recompute rel_path relative to the partition root.
            let rel = f
                .path
                .strip_prefix(&roots[&part])
                .map(|p| format!("{}/{}", part.as_str(), p.to_string_lossy()))
                .unwrap_or(f.rel_path.clone());
            out.push(PolicyFile { rel_path: rel, ..f });
        }
    }
    out
}

fn find_platform_sha(roots: &BTreeMap<Part, PathBuf>) -> Vec<PolicyFile> {
    let mut out = Vec::new();
    let specs = [
        (
            "system",
            "etc/selinux/plat_sepolicy_and_mapping.sha256",
            "plat_sha",
        ),
        (
            "system_ext",
            "etc/selinux/system_ext_sepolicy_and_mapping.sha256",
            "system_ext_sha",
        ),
        (
            "product",
            "etc/selinux/product_sepolicy_and_mapping.sha256",
            "product_sha",
        ),
    ];
    for (part, rel, role) in specs {
        if let Some(root) = part_root(roots, part) {
            if let Some(f) = make_file(root, &part_name(roots, part), rel, role) {
                out.push(f);
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn context_classification_specific_first() {
        assert_eq!(
            classify_contexts_file("hwservice_contexts"),
            Some(ContextKind::HwService)
        );
        assert_eq!(
            classify_contexts_file("vndservice_contexts"),
            Some(ContextKind::VndService)
        );
        assert_eq!(
            classify_contexts_file("service_contexts"),
            Some(ContextKind::Service)
        );
        assert_eq!(
            classify_contexts_file("property_contexts"),
            Some(ContextKind::Property)
        );
        assert_eq!(
            classify_contexts_file("file_contexts"),
            Some(ContextKind::File)
        );
        assert_eq!(
            classify_contexts_file("vendor_hwservice_contexts"),
            Some(ContextKind::HwService)
        );
        assert_eq!(
            classify_contexts_file("vendor_service_contexts"),
            Some(ContextKind::Service)
        );
        assert_eq!(classify_contexts_file("seapp_contexts"), None);
    }

    #[test]
    fn contexts_sort_hw_before_service() {
        let mut files = [
            ContextFile {
                kind: ContextKind::Service,
                file: PolicyFile {
                    part: Part::new("system"),
                    rel_path: "system/etc/selinux/service_contexts".into(),
                    path: PathBuf::from("/x"),
                    role: "service_contexts".into(),
                },
            },
            ContextFile {
                kind: ContextKind::HwService,
                file: PolicyFile {
                    part: Part::new("system"),
                    rel_path: "system/etc/selinux/hwservice_contexts".into(),
                    path: PathBuf::from("/y"),
                    role: "hwservice_contexts".into(),
                },
            },
            ContextFile {
                kind: ContextKind::VndService,
                file: PolicyFile {
                    part: Part::new("vendor"),
                    rel_path: "vendor/etc/selinux/vndservice_contexts".into(),
                    path: PathBuf::from("/z"),
                    role: "vndservice_contexts".into(),
                },
            },
        ];
        files.sort_by_key(context_sort_key);
        let kinds: Vec<_> = files.iter().map(|c| c.kind.clone()).collect();
        assert_eq!(
            kinds,
            vec![
                ContextKind::HwService,
                ContextKind::VndService,
                ContextKind::Service
            ]
        );
    }
}
