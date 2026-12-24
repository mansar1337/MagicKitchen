//! Операции с файловыми системами.

pub mod apk;
pub mod arsc;
pub mod browse;
pub mod erofs_extract;
pub mod explore;
pub mod ext4_extract;
pub mod extract;
pub mod fscontext;
pub mod pack;
pub mod selection;
pub mod tarwriter;

use crate::error::Result;
use std::path::Path;

pub trait FileSystem {
    fn extract(&self, image: &Path, output: &Path) -> Result<()>;
    fn pack(&self, dir: &Path, output: &Path) -> Result<()>;
}
