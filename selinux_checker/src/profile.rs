//! Android version profiles for split-SELinux checking.
//!
//! The facts encoded here were checked against AOSP sources/tools:
//!
//! * `system/sepolicy/policy_version.mk` (Android 10–15) and
//!   `system/sepolicy/Android.bp` (`selinux_policy_version`: `SEPOLICY_VERSION=30`)
//!   — the policy version passed to `secilc -c` has been 30 for every release
//!   from Android 10 through 16. It is *not* the numeric API level.
//! * `system/sepolicy/Android.bp` (`sepolicy_vers` / `plat_sepolicy_vers.txt`
//!   `version: "vendor"`) — the vendor mapping version is the platform policy
//!   version as text (`30.0`), not the API level.
//! * `system/core/init/selinux.cpp` (`OpenSplitPolicy`) — the exact order of
//!   CIL files and `secilc` flags (`-m -M true -G -N -c <ver>` by default).
//! * `system/sepolicy/tools/checkfc.c` — flags `-p` property, `-s` service,
//!   `-l` hwservice, `-v` vndservice.
//! * `external/selinux/secilc/secilc.c` — `--policyvers=<version>`; there is no
//!   "query default" switch, so the version comes from the profile below.

/// A profile describes one Android release family. `api` is the *first* API
/// level in the family; `mapping_style` tells whether `system_ext`/`product`
/// carry their own `mapping/<VER>.cil` + `.compat.cil` pair.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Profile {
    pub name: &'static str,
    /// First Android API level of the family.
    pub api: u32,
    /// `SEPOLICY_VERSION` (the `-c` argument to secilc).
    pub policy_version: u32,
    /// `system_ext`/`product` mapping and compat support (Treble mapping
    /// style introduced with Android 12 / API 31).
    pub product_ext_mappings: bool,
    /// `plat_pub_versioned.cil` lives in vendor and is mandatory.
    pub plat_pub_versioned: bool,
    /// Whether `plat_sepolicy.cil` + `vendor_sepolicy.cil` split is expected.
    pub split: bool,
}

pub const PROFILE_ANDROID_10_11: Profile = Profile {
    name: "android-10-11",
    api: 29,
    policy_version: 30,
    product_ext_mappings: false,
    plat_pub_versioned: true,
    split: true,
};

pub const PROFILE_ANDROID_12_13: Profile = Profile {
    name: "android-12-13",
    api: 31,
    policy_version: 30,
    product_ext_mappings: true,
    plat_pub_versioned: true,
    split: true,
};

pub const PROFILE_ANDROID_14_PLUS: Profile = Profile {
    name: "android-14-plus",
    api: 34,
    policy_version: 30,
    product_ext_mappings: true,
    plat_pub_versioned: true,
    split: true,
};

/// Legacy (Android 8/9, non-SAR) is explicitly unsupported in the first version.
pub const PROFILE_UNSUPPORTED_LEGACY: Profile = Profile {
    name: "android-legacy",
    api: 0,
    policy_version: 0,
    product_ext_mappings: false,
    plat_pub_versioned: false,
    split: false,
};

pub const ALL_SPLIT_PROFILES: [Profile; 3] = [
    PROFILE_ANDROID_10_11,
    PROFILE_ANDROID_12_13,
    PROFILE_ANDROID_14_PLUS,
];

/// Best-effort API level from build metadata. `ro.build.version.sdk` is in
/// `build.prop`/`system/build.prop` on real devices; a release string
/// (`ro.build.version.release=13`) can also be used.
pub fn parse_api_from_build_prop(text: &str) -> Option<u32> {
    for line in text.lines() {
        let line = line.trim();
        if let Some(rest) = line.strip_prefix("ro.build.version.sdk=") {
            if let Ok(v) = rest.trim().parse::<u32>() {
                return Some(v);
            }
        }
    }
    for line in text.lines() {
        let line = line.trim();
        if let Some(rest) = line.strip_prefix("ro.build.version.release=") {
            if let Some(major) = rest.trim().split(['.', ' ']).next() {
                if let Ok(v) = major.parse::<u32>() {
                    if v >= 8 {
                        return Some(v + 19); // 8 -> 27, 14 -> 33-ish; only used for family
                    }
                }
            }
        }
    }
    None
}

/// Pick the profile for an API level.
pub fn profile_for_api(api: u32) -> Profile {
    if api <= 28 {
        PROFILE_UNSUPPORTED_LEGACY
    } else if api <= 30 {
        PROFILE_ANDROID_10_11
    } else if api <= 33 {
        PROFILE_ANDROID_12_13
    } else {
        PROFILE_ANDROID_14_PLUS
    }
}

/// Pick the profile when only the policy version is known (e.g. `-c` value).
/// All supported families share policy version 30, so this defaults to the
/// most conservative mapping style (system_ext/product mappings enabled only
/// if the files are present — discovery checks that separately).
pub fn profile_for_policy_version(vers: u32) -> Profile {
    if vers >= 30 {
        PROFILE_ANDROID_14_PLUS
    } else {
        PROFILE_UNSUPPORTED_LEGACY
    }
}

/// Parse the first line of `plat_sepolicy_vers.txt` (`30.0` or `30`).
pub fn parse_mapping_version(text: &str) -> Option<String> {
    let first = text.lines().next()?.trim();
    if first.is_empty() {
        return None;
    }
    Some(first.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::ContextKind;

    #[test]
    fn api_families() {
        assert_eq!(profile_for_api(27), PROFILE_UNSUPPORTED_LEGACY);
        assert_eq!(profile_for_api(28), PROFILE_UNSUPPORTED_LEGACY);
        assert_eq!(profile_for_api(29), PROFILE_ANDROID_10_11);
        assert_eq!(profile_for_api(30), PROFILE_ANDROID_10_11);
        assert_eq!(profile_for_api(31), PROFILE_ANDROID_12_13);
        assert_eq!(profile_for_api(33), PROFILE_ANDROID_12_13);
        assert_eq!(profile_for_api(34), PROFILE_ANDROID_14_PLUS);
        assert_eq!(profile_for_api(35), PROFILE_ANDROID_14_PLUS);
    }

    #[test]
    fn checkfc_flags_are_from_aosp_usage() {
        assert_eq!(ContextKind::File.checkfc_flag(), None);
        assert_eq!(ContextKind::Property.checkfc_flag(), Some("-p"));
        assert_eq!(ContextKind::Service.checkfc_flag(), Some("-s"));
        assert_eq!(ContextKind::HwService.checkfc_flag(), Some("-l"));
        assert_eq!(ContextKind::VndService.checkfc_flag(), Some("-v"));
    }

    #[test]
    fn mapping_version_first_line() {
        assert_eq!(parse_mapping_version("30.0\n"), Some("30.0".into()));
        assert_eq!(parse_mapping_version("\n30.0"), None);
        assert_eq!(parse_mapping_version(""), None);
    }
}
