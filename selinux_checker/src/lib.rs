//! SELinux Checker — validate Android split-SELinux policy trees the way
//! `init` (`system/core/init/selinux.cpp`) and the `system/sepolicy` build do.
//!
//! Public API:
//! ```no_run
//! use selinux_checker::*;
//! use std::collections::BTreeMap;
//!
//! let mut roots = BTreeMap::new();
//! roots.insert(Part::new("system"), std::path::PathBuf::from("/tmp/system"));
//! roots.insert(Part::new("vendor"), std::path::PathBuf::from("/tmp/vendor"));
//! let ps = discover(roots);
//! let tools = Tools::from_env(None);
//! let opts = Options::default();
//! let report = check(&ps, &tools, &opts, None).unwrap();
//! if report.has_fixable() {
//!     let plan = plan_fix(&report, &ps, false).unwrap();
//!     apply_fix(&plan, &ps, std::path::Path::new("/tmp/backup")).unwrap();
//! }
//! ```
//!
//! All functions are synchronous; threading is the caller's job.

pub mod checker;
pub mod cil;
pub mod discover;
pub mod fixer;
pub mod models;
pub mod profile;
pub mod tools;

pub use checker::{check, Event, Options};
pub use discover::discover;
pub use fixer::{apply_fix, fix_loop, plan_fix, restore_backup};
pub use models::*;
pub use tools::{is_cancelled, with_cancel_flag, Tools};
