//! Data model for SELinux Checker: partitions, issues, reports, fix plans.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fmt;
use std::path::{Path, PathBuf};

/// One unpacked Android partition (system, system_ext, product, vendor, odm…).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct Part(pub String);

impl Part {
    pub fn new(name: impl Into<String>) -> Self {
        Part(name.into())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl From<&str> for Part {
    fn from(s: &str) -> Self {
        Part(s.to_string())
    }
}

impl From<String> for Part {
    fn from(s: String) -> Self {
        Part(s)
    }
}

impl fmt::Display for Part {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Severity {
    Error,
    Warning,
    Info,
}

impl Severity {
    pub fn as_str(self) -> &'static str {
        match self {
            Severity::Error => "error",
            Severity::Warning => "warning",
            Severity::Info => "info",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IssueCode {
    /// Missing `plat_sepolicy_vers.txt`, missing `vendor_sepolicy.cil`, etc.
    MissingPolicyFile,
    /// `plat_pub_versioned.cil` is required by init for split policy.
    MissingVendorPolicy,
    /// `mapping/<VER>.cil` is missing (or the platform mapping file).
    MissingMapping,
    /// Policy layout is monolithic/legacy (Android 8/9 or non-SAR) — not supported yet.
    Unsupported,
    /// `secilc` failed to parse CIL (syntax error).
    CilSyntax,
    /// `secilc` could not resolve a type/attribute/symbol.
    CilUnresolved,
    /// `secilc` reported a duplicate declaration.
    CilRedecl,
    /// Any other `secilc` diagnostics (bad allow, bad class, bad context…).
    CilOther,
    /// strict-neverallow run reported a neverallow violation.
    Neverallow,
    /// `checkfc` found an invalid context/type/attribute in a `*_contexts` file.
    CtxInvalid,
    /// `checkseapp` found a problem in `seapp_contexts`.
    SeappInvalid,
    /// `precompiled_sepolicy` and/or its sha256 sidecars are stale.
    PrecompiledStale,
    /// Optional label check inside the image found mismatched labels.
    LabelMismatch,
    /// A required external binary is not installed.
    ToolMissing,
    /// A tool invocation failed in a non-parseable way or the tool exited with
    /// an error without usable diagnostics.
    ToolFailed,
    /// Malformed or unreadable input file.
    BadInput,
}

impl IssueCode {
    pub fn as_str(self) -> &'static str {
        match self {
            IssueCode::MissingPolicyFile => "missing_policy_file",
            IssueCode::MissingVendorPolicy => "missing_vendor_policy",
            IssueCode::MissingMapping => "missing_mapping",
            IssueCode::Unsupported => "unsupported",
            IssueCode::CilSyntax => "cil_syntax",
            IssueCode::CilUnresolved => "cil_unresolved",
            IssueCode::CilRedecl => "cil_redecl",
            IssueCode::CilOther => "cil_other",
            IssueCode::Neverallow => "neverallow",
            IssueCode::CtxInvalid => "ctx_invalid",
            IssueCode::SeappInvalid => "seapp_invalid",
            IssueCode::PrecompiledStale => "precompiled_stale",
            IssueCode::LabelMismatch => "label_mismatch",
            IssueCode::ToolMissing => "tool_missing",
            IssueCode::ToolFailed => "tool_failed",
            IssueCode::BadInput => "bad_input",
        }
    }

    /// Short human label for the GUI table.
    pub fn label(self) -> &'static str {
        match self {
            IssueCode::MissingPolicyFile => "Missing policy file",
            IssueCode::MissingVendorPolicy => "Missing vendor policy",
            IssueCode::MissingMapping => "Missing mapping",
            IssueCode::Unsupported => "Unsupported policy layout",
            IssueCode::CilSyntax => "CIL syntax error",
            IssueCode::CilUnresolved => "Unresolved CIL reference",
            IssueCode::CilRedecl => "Re-declaration",
            IssueCode::CilOther => "CIL error",
            IssueCode::Neverallow => "Neverallow violation",
            IssueCode::CtxInvalid => "Invalid context",
            IssueCode::SeappInvalid => "Invalid seapp_contexts",
            IssueCode::PrecompiledStale => "Stale precompiled policy",
            IssueCode::LabelMismatch => "Label mismatch",
            IssueCode::ToolMissing => "Tool missing",
            IssueCode::ToolFailed => "Tool failed",
            IssueCode::BadInput => "Bad input file",
        }
    }
}

impl fmt::Display for IssueCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A single finding. `path` is partition-relative (e.g.
/// `vendor/etc/selinux/vendor_sepolicy.cil`), never an absolute host path.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Issue {
    pub code: IssueCode,
    pub severity: Severity,
    /// Absolute path on disk (for opening the file in an editor).
    #[serde(default)]
    pub path: Option<String>,
    /// Partition-relative path, slash-separated.
    #[serde(default)]
    pub rel_path: Option<String>,
    /// Line number; 0 or None means whole-file / not applicable.
    #[serde(default)]
    pub line: Option<u32>,
    pub message: String,
    /// Can `plan_fix` automatically repair this issue?
    pub fixable: bool,
    /// One-line guidance shown when the issue cannot be auto-fixed.
    #[serde(default)]
    pub hint: Option<String>,
}

impl Issue {
    pub fn new(
        code: IssueCode,
        severity: Severity,
        message: impl Into<String>,
        fixable: bool,
    ) -> Self {
        Issue {
            code,
            severity,
            path: None,
            rel_path: None,
            line: None,
            message: message.into(),
            fixable,
            hint: None,
        }
    }

    pub fn with_location(
        mut self,
        path: Option<&Path>,
        rel_path: Option<String>,
        line: Option<u32>,
    ) -> Self {
        self.path = path.map(|p| p.to_string_lossy().into_owned());
        self.rel_path = rel_path;
        self.line = line;
        self
    }

    pub fn with_hint(mut self, hint: impl Into<String>) -> Self {
        self.hint = Some(hint.into());
        self
    }
}

/// Result of a whole check run. Serialized to JSON for the GUI and tests.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Report {
    pub issues: Vec<Issue>,
    /// Raw output of every tool invocation (secilc/checkfc/checkseapp), in order.
    #[serde(default)]
    pub log: String,
    /// Policy layout that was discovered (e.g. "split-cil", "monolithic", "unknown").
    #[serde(default)]
    pub layout: String,
    /// Platform policy version used for `secilc -c`.
    #[serde(default)]
    pub policy_version: Option<u32>,
    /// Which profiles/features were used.
    #[serde(default)]
    pub notes: Vec<String>,
}

impl Report {
    pub fn push(&mut self, issue: Issue) {
        self.issues.push(issue);
    }

    pub fn error_count(&self) -> usize {
        self.issues
            .iter()
            .filter(|i| i.severity == Severity::Error)
            .count()
    }

    pub fn warning_count(&self) -> usize {
        self.issues
            .iter()
            .filter(|i| i.severity == Severity::Warning)
            .count()
    }

    pub fn fixable_count(&self) -> usize {
        self.issues.iter().filter(|i| i.fixable).count()
    }

    pub fn has_fixable(&self) -> bool {
        self.issues.iter().any(|i| i.fixable)
    }

    /// True when the policy is valid: no errors and no warnings. Several
    /// warnings (stale precompiled, neverallow in non-strict mode, labels)
    /// mean init would still boot — only `errors` decide `ok()`.
    pub fn ok(&self) -> bool {
        self.error_count() == 0
    }

    /// Merges issue duplicates that come from repeated tool runs, keeping
    /// first-seen order.
    pub fn dedup(&mut self) {
        let mut seen = std::collections::HashSet::new();
        self.issues.retain(|i| {
            seen.insert((
                i.code,
                i.severity,
                i.rel_path.clone(),
                i.path.clone(),
                i.line,
                i.message.clone(),
            ))
        });
    }
}

/// A proposed text edit to a file: replace `[start_byte, end_byte)` with
/// `replacement` in the file's original bytes. Byte ranges, never line numbers,
/// so multiple edits can be applied in one pass while preserving line count.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TextEdit {
    pub start: usize,
    pub end: usize,
    pub replacement: String,
}

/// One entry in a fix plan. Exactly one of `edits` / `delete` / `replace_with`
/// is expected. `diff` is a unified-ish preview string for display.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Change {
    pub rel_path: String,
    #[serde(default)]
    pub path: String,
    /// Line where the first edit starts (1-based), if applicable.
    #[serde(default)]
    pub line: Option<u32>,
    /// What the change does ("comment out form", "delete stale file", …).
    pub action: String,
    /// Human-readable diff preview.
    pub diff: String,
    /// Text edits (for CIL/contexts commenting).
    #[serde(default)]
    pub edits: Vec<TextEdit>,
    /// Delete the file on apply.
    #[serde(default)]
    pub delete: bool,
    /// Replace file contents wholesale (new values computed by plan).
    #[serde(default)]
    pub replace_with: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Plan {
    pub changes: Vec<Change>,
}

impl Plan {
    pub fn is_empty(&self) -> bool {
        self.changes.is_empty()
    }
}

/// What a policy set consists of once discovered.
#[derive(Debug, Clone, Default)]
pub struct PolicySet {
    /// `Part -> root directory` exactly as the caller passed to `discover`.
    pub roots: BTreeMap<Part, PathBuf>,
    /// Policy layout: "split-cil", "monolithic", "unsupported", "unknown".
    pub layout: String,
    /// Platform SELinux policy version (`secilc -c`), derived from the Android
    /// profile inferred from the tree.
    pub platform_version: Option<u32>,
    /// Vendor mapping version as found in `plat_sepolicy_vers.txt`.
    pub vendor_mapping_version: Option<String>,
    /// Android API level inferred from the policy version / tree.
    pub android_api: Option<u32>,
    /// CIL files in the exact order `init` passes them to `secilc`.
    pub cil_files: Vec<PolicyFile>,
    /// `*_contexts` files classified from most specific to most general.
    pub context_files: Vec<ContextFile>,
    /// `seapp_contexts` files.
    pub seapp_files: Vec<PolicyFile>,
    /// `mac_permissions.xml` files (checked for well-formed XML + seapp cross-refs).
    pub mac_permissions: Vec<PolicyFile>,
    /// `precompiled_sepolicy` file, if present.
    pub precompiled: Option<PolicyFile>,
    /// Sha256 sidecars next to `precompiled_sepolicy`.
    pub precompiled_sha: Vec<PolicyFile>,
    /// Platform sha256 sidecars (system/system_ext/product).
    pub platform_sha: Vec<PolicyFile>,
    /// Problems found during discovery (missing required files etc.).
    pub issues: Vec<Issue>,
    /// Whether a split-cil policy was found.
    pub split: bool,
    /// Free-form notes recorded during discovery.
    pub notes: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PolicyFile {
    pub part: Part,
    /// Partition-relative path, slash separated.
    pub rel_path: String,
    pub path: PathBuf,
    /// Role of the file in the ordering (e.g. "platform", "plat_mapping").
    pub role: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ContextKind {
    File,
    Property,
    Service,
    HwService,
    VndService,
}

impl ContextKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            ContextKind::File => "file_contexts",
            ContextKind::Property => "property_contexts",
            ContextKind::Service => "service_contexts",
            ContextKind::HwService => "hwservice_contexts",
            ContextKind::VndService => "vndservice_contexts",
        }
    }

    /// `checkfc` flag for this context kind. Verified against
    /// `system/sepolicy/tools/checkfc.c` (`getopt(argc, argv, "clpsvet")`):
    /// `-p` property, `-s` service, `-l` hwservice, `-v` vndservice, no flag
    /// for `file_contexts`.
    pub fn checkfc_flag(&self) -> Option<&'static str> {
        match self {
            ContextKind::File => None,
            ContextKind::Property => Some("-p"),
            ContextKind::Service => Some("-s"),
            ContextKind::HwService => Some("-l"),
            ContextKind::VndService => Some("-v"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContextFile {
    pub kind: ContextKind,
    pub file: PolicyFile,
}
