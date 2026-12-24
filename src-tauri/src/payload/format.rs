//! Разбор заголовка и манифеста `payload.bin` без внешних крейтов.
//!
//! Формат: заголовок `CrAU`, big-endian версия, размер манифеста, для
//! версии 2 — размер подписи метаданных, затем protobuf-манифест
//! `DeltaArchiveManifest`. Из манифеста нам нужны только размер блока,
//! разделы, их размеры/хеши и операции `InstallOperation`; остальные поля
//! пропускаются по wire-типу.

use crate::error::{MagicError, Result};
use std::fs::File;
use std::io::Read;
use std::path::Path;

const MAGIC: &[u8; 4] = b"CrAU";
const DEFAULT_BLOCK_SIZE: u64 = 4096;
const MAX_MANIFEST_SIZE: u64 = 512 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Extent {
    pub start_block: u64,
    pub num_blocks: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OperationType {
    Replace,
    ReplaceBz,
    Move,
    Bsdiff,
    SourceCopy,
    SourceBsdiff,
    Zero,
    Discard,
    ReplaceXz,
    Puffdiff,
    BrotliBsdiff,
    Zucchini,
    Lz4diffBsdiff,
    Lz4diffPuffdiff,
    Zstd,
    Unknown(u64),
}

impl OperationType {
    fn from_raw(value: u64) -> Self {
        match value {
            0 => Self::Replace,
            1 => Self::ReplaceBz,
            2 => Self::Move,
            3 => Self::Bsdiff,
            4 => Self::SourceCopy,
            5 => Self::SourceBsdiff,
            6 => Self::Zero,
            7 => Self::Discard,
            8 => Self::ReplaceXz,
            9 => Self::Puffdiff,
            10 => Self::BrotliBsdiff,
            11 => Self::Zucchini,
            12 => Self::Lz4diffBsdiff,
            13 => Self::Lz4diffPuffdiff,
            14 => Self::Zstd,
            other => Self::Unknown(other),
        }
    }

    /// Операции инкрементального OTA, которым нужен старый образ раздела.
    pub fn is_differential(self) -> bool {
        matches!(
            self,
            Self::Move
                | Self::Bsdiff
                | Self::SourceCopy
                | Self::SourceBsdiff
                | Self::Puffdiff
                | Self::BrotliBsdiff
                | Self::Zucchini
                | Self::Lz4diffBsdiff
                | Self::Lz4diffPuffdiff
        )
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Replace => "REPLACE",
            Self::ReplaceBz => "REPLACE_BZ",
            Self::Move => "MOVE",
            Self::Bsdiff => "BSDIFF",
            Self::SourceCopy => "SOURCE_COPY",
            Self::SourceBsdiff => "SOURCE_BSDIFF",
            Self::Zero => "ZERO",
            Self::Discard => "DISCARD",
            Self::ReplaceXz => "REPLACE_XZ",
            Self::Puffdiff => "PUFFDIFF",
            Self::BrotliBsdiff => "BROTLI_BSDIFF",
            Self::Zucchini => "ZUCCHINI",
            Self::Lz4diffBsdiff => "LZ4DIFF_BSDIFF",
            Self::Lz4diffPuffdiff => "LZ4DIFF_PUFFDIFF",
            Self::Zstd => "REPLACE_ZSTD",
            Self::Unknown(_) => "UNKNOWN",
        }
    }
}

#[derive(Debug, Clone)]
pub struct InstallOperation {
    pub op_type: OperationType,
    pub data_offset: u64,
    pub data_length: u64,
    pub dst_extents: Vec<Extent>,
    pub dst_length: Option<u64>,
}

#[derive(Debug, Clone)]
pub struct PartitionUpdate {
    pub partition_name: String,
    pub filesystem_type: Option<String>,
    pub size: Option<u64>,
    pub hash: Option<Vec<u8>>,
    pub operations: Vec<InstallOperation>,
}

#[derive(Debug, Clone)]
pub struct Manifest {
    pub block_size: u64,
    pub partitions: Vec<PartitionUpdate>,
}

#[derive(Debug, Clone)]
pub struct ParsedPayload {
    pub manifest: Manifest,
    pub data_offset: u64,
}

fn parse_error(message: impl Into<String>) -> MagicError {
    MagicError::ParseError(message.into())
}

/// Читает заголовок и protobuf-манифест локального `payload.bin`.
pub fn parse_payload_file(path: &Path) -> Result<ParsedPayload> {
    let mut file = File::open(path)?;
    let file_size = file.metadata()?.len();
    if file_size < 20 {
        return Err(parse_error("Payload file is too short"));
    }

    let mut header = [0u8; 24];
    file.read_exact(&mut header[..20])?;

    if &header[..4] != MAGIC {
        return Err(parse_error("Invalid payload file: magic 'CrAU' not found"));
    }

    let version = u64::from_be_bytes(header[4..12].try_into().unwrap());
    let manifest_size = u64::from_be_bytes(header[12..20].try_into().unwrap());

    let (header_len, metadata_signature_size) = match version {
        1 => (20u64, 0u64),
        2 => {
            if file_size < 24 {
                return Err(parse_error("Payload header is truncated"));
            }
            file.read_exact(&mut header[20..24])?;
            let signature_size = u32::from_be_bytes(header[20..24].try_into().unwrap()) as u64;
            (24u64, signature_size)
        }
        _ => {
            return Err(parse_error(format!(
                "Unsupported payload version: {}",
                version
            )))
        }
    };

    if manifest_size == 0 {
        return Err(parse_error("Payload manifest is empty"));
    }
    if manifest_size > MAX_MANIFEST_SIZE {
        return Err(parse_error(format!(
            "Payload manifest is too large ({} bytes)",
            manifest_size
        )));
    }

    let data_offset = header_len
        .checked_add(manifest_size)
        .and_then(|v| v.checked_add(metadata_signature_size))
        .ok_or_else(|| parse_error("Payload header sizes overflow"))?;
    if data_offset > file_size {
        return Err(parse_error(format!(
            "Payload is truncated: header and manifest need {} bytes, file has {}",
            data_offset, file_size
        )));
    }

    let mut manifest_bytes = vec![0u8; manifest_size as usize];
    file.read_exact(&mut manifest_bytes)?;

    let manifest = parse_manifest(&manifest_bytes)?;
    Ok(ParsedPayload {
        manifest,
        data_offset,
    })
}

fn parse_manifest(bytes: &[u8]) -> Result<Manifest> {
    let mut reader = ProtoReader::new(bytes);
    let mut block_size = DEFAULT_BLOCK_SIZE;
    let mut partitions = Vec::new();

    while let Some((field, wire)) = reader.next_tag()? {
        match (field, wire) {
            (3, 0) => {
                block_size = reader.read_varint()?;
                if block_size == 0 {
                    return Err(parse_error("Payload manifest has zero block size"));
                }
            }
            (13, 2) => {
                let message = reader.read_len_delimited()?;
                partitions.push(parse_partition(message)?);
            }
            _ => reader.skip(wire)?,
        }
    }

    Ok(Manifest {
        block_size,
        partitions,
    })
}

fn parse_partition(bytes: &[u8]) -> Result<PartitionUpdate> {
    let mut reader = ProtoReader::new(bytes);
    let mut partition_name = None;
    let mut filesystem_type = None;
    let mut size = None;
    let mut hash = None;
    let mut operations = Vec::new();

    while let Some((field, wire)) = reader.next_tag()? {
        match (field, wire) {
            (1, 2) => partition_name = Some(reader.read_string()?),
            (4, 2) => filesystem_type = Some(reader.read_string()?),
            (7, 2) => {
                let info = reader.read_len_delimited()?;
                let (parsed_size, parsed_hash) = parse_partition_info(info)?;
                if parsed_size.is_some() {
                    size = parsed_size;
                }
                if parsed_hash.is_some() {
                    hash = parsed_hash;
                }
            }
            (8, 2) => {
                let operation = reader.read_len_delimited()?;
                operations.push(parse_operation(operation)?);
            }
            _ => reader.skip(wire)?,
        }
    }

    let partition_name = partition_name
        .filter(|name| !name.is_empty())
        .ok_or_else(|| parse_error("Payload partition is missing partition_name"))?;
    if !is_safe_partition_name(&partition_name) {
        return Err(parse_error(format!(
            "Payload contains an unsafe partition name: {:?}",
            partition_name
        )));
    }

    Ok(PartitionUpdate {
        partition_name,
        filesystem_type,
        size,
        hash,
        operations,
    })
}

fn parse_partition_info(bytes: &[u8]) -> Result<(Option<u64>, Option<Vec<u8>>)> {
    let mut reader = ProtoReader::new(bytes);
    let mut size = None;
    let mut hash = None;

    while let Some((field, wire)) = reader.next_tag()? {
        match (field, wire) {
            (1, 0) => size = Some(reader.read_varint()?),
            (2, 2) => hash = Some(reader.read_len_delimited()?.to_vec()),
            _ => reader.skip(wire)?,
        }
    }

    Ok((size, hash))
}

fn parse_operation(bytes: &[u8]) -> Result<InstallOperation> {
    let mut reader = ProtoReader::new(bytes);
    let mut op_type = None;
    let mut data_offset = 0u64;
    let mut data_length = 0u64;
    let mut dst_extents = Vec::new();
    let mut dst_length = None;

    while let Some((field, wire)) = reader.next_tag()? {
        match (field, wire) {
            (1, 0) => op_type = Some(OperationType::from_raw(reader.read_varint()?)),
            (2, 0) => data_offset = reader.read_varint()?,
            (3, 0) => data_length = reader.read_varint()?,
            (6, 2) => {
                let extent = reader.read_len_delimited()?;
                dst_extents.push(parse_extent(extent)?);
            }
            (7, 0) => dst_length = Some(reader.read_varint()?),
            _ => reader.skip(wire)?,
        }
    }

    let op_type =
        op_type.ok_or_else(|| parse_error("Payload operation is missing its type field"))?;

    Ok(InstallOperation {
        op_type,
        data_offset,
        data_length,
        dst_extents,
        dst_length,
    })
}

fn parse_extent(bytes: &[u8]) -> Result<Extent> {
    let mut reader = ProtoReader::new(bytes);
    let mut start_block = 0u64;
    let mut num_blocks = 0u64;

    while let Some((field, wire)) = reader.next_tag()? {
        match (field, wire) {
            (1, 0) => start_block = reader.read_varint()?,
            (2, 0) => num_blocks = reader.read_varint()?,
            _ => reader.skip(wire)?,
        }
    }

    Ok(Extent {
        start_block,
        num_blocks,
    })
}

fn is_safe_partition_name(name: &str) -> bool {
    name != "." && name != ".." && !name.chars().any(|c| matches!(c, '/' | '\\' | '\0' | ':'))
}

/// Минимальный декодер protobuf wire-формата: только то, что нужно для
/// манифеста, с пропуском неизвестных полей.
struct ProtoReader<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> ProtoReader<'a> {
    fn new(buf: &'a [u8]) -> Self {
        Self { buf, pos: 0 }
    }

    fn remaining(&self) -> usize {
        self.buf.len().saturating_sub(self.pos)
    }

    fn read_byte(&mut self) -> Result<u8> {
        let byte = *self
            .buf
            .get(self.pos)
            .ok_or_else(|| parse_error("Truncated payload manifest"))?;
        self.pos += 1;
        Ok(byte)
    }

    fn read_varint(&mut self) -> Result<u64> {
        let mut value = 0u64;
        let mut shift = 0u32;
        for index in 0..10 {
            let byte = self.read_byte()?;
            if index == 9 && byte > 1 {
                return Err(parse_error("Varint overflow in payload manifest"));
            }
            value |= ((byte & 0x7f) as u64) << shift;
            if byte & 0x80 == 0 {
                return Ok(value);
            }
            shift += 7;
        }
        Err(parse_error("Varint overflow in payload manifest"))
    }

    fn next_tag(&mut self) -> Result<Option<(u32, u8)>> {
        if self.pos == self.buf.len() {
            return Ok(None);
        }
        let key = self.read_varint()?;
        let field = key >> 3;
        let wire = (key & 7) as u8;
        if field == 0 || field > u32::MAX as u64 {
            return Err(parse_error("Invalid field number in payload manifest"));
        }
        if wire > 5 {
            return Err(parse_error(format!(
                "Invalid protobuf wire type {} in payload manifest",
                wire
            )));
        }
        Ok(Some((field as u32, wire)))
    }

    fn read_len_delimited(&mut self) -> Result<&'a [u8]> {
        let len = self.read_varint()?;
        let len =
            usize::try_from(len).map_err(|_| parse_error("Length-delimited field is too large"))?;
        if len > self.remaining() {
            return Err(parse_error(
                "Truncated length-delimited field in payload manifest",
            ));
        }
        let start = self.pos;
        self.pos += len;
        Ok(&self.buf[start..self.pos])
    }

    fn read_string(&mut self) -> Result<String> {
        let bytes = self.read_len_delimited()?;
        std::str::from_utf8(bytes)
            .map(str::to_owned)
            .map_err(|_| parse_error("Invalid UTF-8 string in payload manifest"))
    }

    fn skip(&mut self, wire: u8) -> Result<()> {
        match wire {
            0 => {
                self.read_varint()?;
                Ok(())
            }
            1 => self.skip_bytes(8),
            2 => {
                let len = self.read_varint()?;
                let len = usize::try_from(len)
                    .map_err(|_| parse_error("Length-delimited field is too large"))?;
                self.skip_bytes(len)
            }
            5 => self.skip_bytes(4),
            _ => Err(parse_error(format!(
                "Unsupported protobuf wire type {} in payload manifest",
                wire
            ))),
        }
    }

    fn skip_bytes(&mut self, len: usize) -> Result<()> {
        if len > self.remaining() {
            return Err(parse_error("Truncated field in payload manifest"));
        }
        self.pos += len;
        Ok(())
    }
}
