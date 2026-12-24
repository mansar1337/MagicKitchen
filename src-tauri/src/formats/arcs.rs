//! Extractor for the small `ARCS` resource container.
//!
//! The container is little-endian: `ARCS`, version (u32), entry count (u32),
//! followed by entries. Each entry stores a UTF-8 path length (u16),
//! compression (u8: 0 raw, 1 zlib, 2 zstd), offset, packed size and unpacked
//! size (all u64), then the path bytes.

use crate::error::{MagicError, Result};
use flate2::read::ZlibDecoder;
use std::fs::{self, File, OpenOptions};
use std::io::{Cursor, Read, Seek, SeekFrom, Write};
use std::path::{Component, Path, PathBuf};

const MAGIC: &[u8; 4] = b"ARCS";
const MAX_ENTRIES: u32 = 1_000_000;
const MAX_FILE_SIZE: u64 = 4 * 1024 * 1024 * 1024;

#[derive(Debug, Clone)]
struct Entry {
    path: PathBuf,
    compression: u8,
    offset: u64,
    packed_size: u64,
    unpacked_size: u64,
}

pub fn is_arcs(path: &Path) -> Result<bool> {
    let mut file = File::open(path)?;
    let mut magic = [0; 4];
    Ok(file.read_exact(&mut magic).is_ok() && &magic == MAGIC)
}

pub fn extract(path: &Path, output: &Path) -> Result<()> {
    let mut file = File::open(path)?;
    let entries = read_index(&mut file)?;
    let archive_len = file.metadata()?.len();
    fs::create_dir_all(output)?;

    for entry in entries {
        crate::cancel::check()?;
        let end = entry.offset.checked_add(entry.packed_size).ok_or_else(|| {
            MagicError::CorruptedData(format!(
                "{} has an overflowing data range",
                entry.path.display()
            ))
        })?;
        if end > archive_len
            || entry.packed_size > usize::MAX as u64
            || entry.unpacked_size > MAX_FILE_SIZE
        {
            return Err(MagicError::CorruptedData(format!(
                "invalid size for {}",
                entry.path.display()
            )));
        }

        let destination = output.join(&entry.path);
        if let Some(parent) = destination.parent() {
            fs::create_dir_all(parent)?;
        }
        let mut data = vec![0u8; entry.packed_size as usize];
        file.seek(SeekFrom::Start(entry.offset))?;
        file.read_exact(&mut data)?;
        let decoded = decode(&data, entry.compression, entry.unpacked_size)?;
        let mut out = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(destination)?;
        out.write_all(&decoded)?;
    }
    Ok(())
}

fn read_index(file: &mut File) -> Result<Vec<Entry>> {
    let mut header = [0u8; 12];
    file.read_exact(&mut header)?;
    if &header[..4] != MAGIC {
        return Err(MagicError::InvalidSignature("expected ARCS".into()));
    }
    let version = u32::from_le_bytes(header[4..8].try_into().unwrap());
    if version != 1 {
        return Err(MagicError::UnsupportedFormat(format!(
            "ARCS version {}",
            version
        )));
    }
    let count = u32::from_le_bytes(header[8..12].try_into().unwrap());
    if count > MAX_ENTRIES {
        return Err(MagicError::CorruptedData("too many ARCS entries".into()));
    }
    let mut entries = Vec::with_capacity(count as usize);
    for _ in 0..count {
        crate::cancel::check()?;
        let mut fixed = [0u8; 28];
        file.read_exact(&mut fixed)?;
        let path_len = u16::from_le_bytes(fixed[..2].try_into().unwrap()) as usize;
        let compression = fixed[2];
        if !matches!(compression, 0..=2) {
            return Err(MagicError::UnsupportedFormat(format!(
                "ARCS compression {}",
                compression
            )));
        }
        let offset = u64::from_le_bytes(fixed[4..12].try_into().unwrap());
        let packed_size = u64::from_le_bytes(fixed[12..20].try_into().unwrap());
        let unpacked_size = u64::from_le_bytes(fixed[20..28].try_into().unwrap());
        let mut name = vec![0u8; path_len];
        file.read_exact(&mut name)?;
        let name = std::str::from_utf8(&name)
            .map_err(|_| MagicError::CorruptedData("ARCS path is not UTF-8".into()))?;
        entries.push(Entry {
            path: safe_path(name)?,
            compression,
            offset,
            packed_size,
            unpacked_size,
        });
    }
    let index_end = file.stream_position()?;
    if entries.iter().any(|e| e.offset < index_end) {
        return Err(MagicError::CorruptedData(
            "ARCS data overlaps its index".into(),
        ));
    }
    Ok(entries)
}

fn safe_path(path: &str) -> Result<PathBuf> {
    let mut result = PathBuf::new();
    for component in Path::new(path).components() {
        match component {
            Component::Normal(part) => result.push(part),
            _ => {
                return Err(MagicError::CorruptedData(format!(
                    "unsafe ARCS path: {}",
                    path
                )))
            }
        }
    }
    if result.as_os_str().is_empty() {
        return Err(MagicError::CorruptedData("empty ARCS path".into()));
    }
    Ok(result)
}

fn decode(data: &[u8], compression: u8, expected: u64) -> Result<Vec<u8>> {
    let decoded = match compression {
        0 => data.to_vec(),
        1 => {
            let mut out = Vec::new();
            ZlibDecoder::new(Cursor::new(data)).read_to_end(&mut out)?;
            out
        }
        2 => zstd::stream::decode_all(Cursor::new(data))
            .map_err(|e| MagicError::ExtractError(e.to_string()))?,
        _ => unreachable!(),
    };
    if decoded.len() as u64 != expected {
        return Err(MagicError::CorruptedData(format!(
            "ARCS size mismatch: expected {}, got {}",
            expected,
            decoded.len()
        )));
    }
    Ok(decoded)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn rejects_parent_paths() {
        assert!(safe_path("../escape").is_err());
    }

    #[test]
    fn decodes_zlib() {
        let mut encoder =
            flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
        encoder.write_all(b"hello").unwrap();
        let compressed = encoder.finish().unwrap();
        assert_eq!(decode(&compressed, 1, 5).unwrap(), b"hello");
    }
}
