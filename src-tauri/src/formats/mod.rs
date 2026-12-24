//! Форматы образов.

pub mod arcs;
pub mod erofs;
pub mod ext4;
pub mod sparse;

use crate::error::Result;
use std::path::Path;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImageFormat {
    Raw,
    Sparse,
    Super,
    Ext4,
    Erofs,
    Squashfs,
    Fat,
    Ntfs,
    Iso9660,
    Udf,
    Payload,
    Arcs,
    Unknown,
}

impl ImageFormat {
    pub fn name(&self) -> &'static str {
        match self {
            ImageFormat::Raw => "raw",
            ImageFormat::Sparse => "sparse",
            ImageFormat::Super => "super",
            ImageFormat::Ext4 => "ext4",
            ImageFormat::Erofs => "erofs",
            ImageFormat::Squashfs => "squashfs",
            ImageFormat::Fat => "fat",
            ImageFormat::Ntfs => "ntfs",
            ImageFormat::Iso9660 => "iso9660",
            ImageFormat::Udf => "udf",
            ImageFormat::Payload => "payload",
            ImageFormat::Arcs => "arcs",
            ImageFormat::Unknown => "unknown",
        }
    }

    pub fn from_name(name: &str) -> Option<Self> {
        match name.to_lowercase().as_str() {
            "raw" => Some(ImageFormat::Raw),
            "sparse" => Some(ImageFormat::Sparse),
            "super" => Some(ImageFormat::Super),
            "ext4" => Some(ImageFormat::Ext4),
            "erofs" => Some(ImageFormat::Erofs),
            "squashfs" => Some(ImageFormat::Squashfs),
            "fat" | "fat32" | "exfat" => Some(ImageFormat::Fat),
            "ntfs" => Some(ImageFormat::Ntfs),
            "iso9660" => Some(ImageFormat::Iso9660),
            "udf" => Some(ImageFormat::Udf),
            "payload" | "ota" => Some(ImageFormat::Payload),
            "arcs" => Some(ImageFormat::Arcs),
            _ => None,
        }
    }
}

pub fn detect_format(path: &Path) -> Result<ImageFormat> {
    if crate::payload::is_payload(path) {
        return Ok(ImageFormat::Payload);
    }
    if arcs::is_arcs(path)? {
        return Ok(ImageFormat::Arcs);
    }
    // Super может быть sparse-контейнером, поэтому проверяем его раньше
    // общего sparse: иначе образ unpack'ится как обычный sparse-ext4.
    if crate::superimg::is_super(path) {
        return Ok(ImageFormat::Super);
    }
    if sparse::is_sparse(path)? {
        return Ok(ImageFormat::Sparse);
    }
    if ext4::is_ext(path)? {
        return Ok(ImageFormat::Ext4);
    }
    if erofs::is_erofs(path)? {
        return Ok(ImageFormat::Erofs);
    }
    Ok(ImageFormat::Raw)
}

pub fn supported_formats() -> Vec<&'static str> {
    vec![
        "raw", "sparse", "ext4", "erofs", "squashfs", "fat", "ntfs", "iso9660", "udf", "payload",
        "arcs", "super",
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn short_files_are_raw() {
        let dir = tempfile::tempdir().unwrap();
        for (name, contents) in [("empty", b"".as_slice()), ("tiny", b"abc".as_slice())] {
            let path = dir.path().join(name);
            std::fs::write(&path, contents).unwrap();
            assert_eq!(detect_format(&path).unwrap(), ImageFormat::Raw);
        }
    }
}
