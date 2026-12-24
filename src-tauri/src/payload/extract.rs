//! Извлечение одного раздела из `payload.bin`.
//!
//! Поддерживаются полноценные операции REPLACE, REPLACE_BZ, REPLACE_XZ,
//! REPLACE_ZSTD, ZERO и DISCARD. Инкрементальные операции (SOURCE_COPY,
//! BSDIFF и т.п.) требуют старый образ раздела и здесь не поддерживаются —
//! для них возвращается понятная ошибка.
//!
//! Данные читаются позиционно (`pread`/`seek_read`) из одного файла
//! `payload.bin`, а запись идёт в отдельный файл раздела. Буферы
//! переиспользуются между операциями, нулевые области остаются разреженными
//! (sparse) дырами заранее выставленного размера.

use super::format::{Extent, InstallOperation, OperationType, PartitionUpdate};
use crate::cancel::CancelToken;
use crate::error::{MagicError, Result};
use bzip2::bufread::BzDecoder;
use liblzma::bufread::XzDecoder;
use std::fs::File;
use std::io::{self, BufReader, Read, Seek, SeekFrom, Write};
use std::path::Path;

const IO_BUFFER_SIZE: usize = 1024 * 1024;
const COMPRESSED_BUFFER_SIZE: usize = 256 * 1024;

pub trait ProgressSink: Sync {
    fn on_start(&self, total_operations: u64);
    fn on_progress(&self, completed: u64, total_operations: u64);
    fn on_complete(&self, total_operations: u64);
}

pub fn extract_partition(
    payload_path: &Path,
    data_offset: u64,
    block_size: u64,
    partition: &PartitionUpdate,
    output_path: &Path,
    reporter: &dyn ProgressSink,
    token: &CancelToken,
) -> Result<()> {
    let total_ops = partition.operations.len() as u64;
    reporter.on_start(total_ops);

    validate_operations(partition)?;
    let partition_size = partition_size(partition, block_size)?;

    let payload_file = File::open(payload_path)?;
    let payload_len = payload_file.metadata()?.len();
    if payload_len < data_offset {
        return Err(MagicError::CorruptedData(format!(
            "Payload is truncated: data starts at {} but file has {} bytes",
            data_offset, payload_len
        )));
    }

    let mut out = File::create(output_path)?;
    if let Err(err) = out.set_len(partition_size) {
        drop(out);
        let _ = std::fs::remove_file(output_path);
        return Err(err.into());
    }

    let result = (|| -> Result<()> {
        let mut io_buf = vec![0u8; IO_BUFFER_SIZE];

        for (index, operation) in partition.operations.iter().enumerate() {
            token.check()?;
            apply_operation(
                &payload_file,
                data_offset,
                payload_len,
                block_size,
                operation,
                index,
                &mut out,
                &mut io_buf,
                token,
            )?;
            reporter.on_progress((index + 1) as u64, total_ops);
        }

        token.check()?;
        out.flush()?;
        Ok(())
    })();

    match result {
        Ok(()) => {
            reporter.on_complete(total_ops);
            Ok(())
        }
        Err(err) => {
            drop(out);
            let _ = std::fs::remove_file(output_path);
            Err(err)
        }
    }
}

fn validate_operations(partition: &PartitionUpdate) -> Result<()> {
    for (index, operation) in partition.operations.iter().enumerate() {
        match operation.op_type {
            OperationType::Replace
            | OperationType::ReplaceBz
            | OperationType::ReplaceXz
            | OperationType::Zstd
            | OperationType::Zero
            | OperationType::Discard => {}
            OperationType::Unknown(raw) => {
                return Err(MagicError::UnsupportedFormat(format!(
                    "Partition '{}' uses unsupported operation type {} at index {}",
                    partition.partition_name, raw, index
                )));
            }
            other if other.is_differential() => {
                return Err(MagicError::UnsupportedFormat(format!(
                    "Partition '{}' contains differential OTA operation {} at index {}; \
                     incremental payloads are not supported, use a full OTA payload",
                    partition.partition_name,
                    other.label(),
                    index
                )));
            }
            other => {
                return Err(MagicError::UnsupportedFormat(format!(
                    "Partition '{}' uses unsupported operation {} at index {}",
                    partition.partition_name,
                    other.label(),
                    index
                )));
            }
        }
    }
    Ok(())
}

fn partition_size(partition: &PartitionUpdate, block_size: u64) -> Result<u64> {
    let mut max_end = 0u64;
    for (index, operation) in partition.operations.iter().enumerate() {
        for extent in &operation.dst_extents {
            let (start, len) = checked_extent_bounds(extent, block_size, index)?;
            let end = start.checked_add(len).ok_or_else(|| {
                MagicError::CorruptedData(format!(
                    "Operation {} destination extent overflows",
                    index
                ))
            })?;
            max_end = max_end.max(end);
        }
    }

    let declared = partition.size.filter(|&size| size > 0);
    if let Some(declared_size) = declared {
        if max_end > declared_size {
            return Err(MagicError::CorruptedData(format!(
                "Partition '{}' operations write up to {} bytes, past declared size {}",
                partition.partition_name, max_end, declared_size
            )));
        }
    }

    let size = declared.unwrap_or(max_end);
    if size == 0 {
        return Err(MagicError::CorruptedData(format!(
            "Partition '{}' has no size and no destination extents",
            partition.partition_name
        )));
    }
    Ok(size)
}

fn checked_extent_bounds(extent: &Extent, block_size: u64, index: usize) -> Result<(u64, u64)> {
    let start = extent.start_block.checked_mul(block_size).ok_or_else(|| {
        MagicError::CorruptedData(format!(
            "Operation {} destination extent start overflows",
            index
        ))
    })?;
    let len = extent.num_blocks.checked_mul(block_size).ok_or_else(|| {
        MagicError::CorruptedData(format!(
            "Operation {} destination extent length overflows",
            index
        ))
    })?;
    Ok((start, len))
}

fn extents_capacity(extents: &[Extent], block_size: u64, index: usize) -> Result<u64> {
    let mut capacity = 0u64;
    for extent in extents {
        let (_, len) = checked_extent_bounds(extent, block_size, index)?;
        capacity = capacity.checked_add(len).ok_or_else(|| {
            MagicError::CorruptedData(format!("Operation {} destination extents overflow", index))
        })?;
    }
    Ok(capacity)
}

#[allow(clippy::too_many_arguments)]
fn apply_operation(
    payload_file: &File,
    data_offset: u64,
    payload_len: u64,
    block_size: u64,
    operation: &InstallOperation,
    index: usize,
    out: &mut File,
    io_buf: &mut [u8],
    token: &CancelToken,
) -> Result<()> {
    match operation.op_type {
        // Файл раздела уже имеет полный размер и создан заново, поэтому
        // незаписанные и явно нулевые области остаются разреженными нулями.
        OperationType::Zero | OperationType::Discard => Ok(()),
        OperationType::Replace => {
            if operation.data_length == 0 {
                return Ok(());
            }
            let capacity = extents_capacity(&operation.dst_extents, block_size, index)?;
            if operation.data_length > capacity {
                return Err(MagicError::CorruptedData(format!(
                    "Operation {} (REPLACE): data length {} exceeds destination extents capacity {}",
                    index, operation.data_length, capacity
                )));
            }
            let start =
                operation_data_start(data_offset, payload_len, operation, index, "REPLACE")?;
            let mut reader = PayloadRange::new(payload_file, start, operation.data_length, token);
            write_exact_to_extents(
                &mut reader,
                out,
                &operation.dst_extents,
                block_size,
                operation.data_length,
                io_buf,
                token,
                "REPLACE",
                index,
            )
        }
        OperationType::ReplaceBz => {
            let start =
                operation_data_start(data_offset, payload_len, operation, index, "REPLACE_BZ")?;
            let range = PayloadRange::new(payload_file, start, operation.data_length, token);
            let mut decoder =
                BzDecoder::new(BufReader::with_capacity(COMPRESSED_BUFFER_SIZE, range));
            decode_to_extents(
                &mut decoder,
                out,
                block_size,
                operation,
                io_buf,
                token,
                "REPLACE_BZ",
                index,
            )
        }
        OperationType::ReplaceXz => {
            let start =
                operation_data_start(data_offset, payload_len, operation, index, "REPLACE_XZ")?;
            let range = PayloadRange::new(payload_file, start, operation.data_length, token);
            let mut decoder =
                XzDecoder::new(BufReader::with_capacity(COMPRESSED_BUFFER_SIZE, range));
            decode_to_extents(
                &mut decoder,
                out,
                block_size,
                operation,
                io_buf,
                token,
                "REPLACE_XZ",
                index,
            )
        }
        OperationType::Zstd => {
            let start =
                operation_data_start(data_offset, payload_len, operation, index, "REPLACE_ZSTD")?;
            let range = PayloadRange::new(payload_file, start, operation.data_length, token);
            let buffered = BufReader::with_capacity(COMPRESSED_BUFFER_SIZE, range);
            let mut decoder = zstd::stream::read::Decoder::with_buffer(buffered).map_err(|e| {
                MagicError::ExtractError(format!(
                    "Operation {} (REPLACE_ZSTD): cannot start decoder: {}",
                    index, e
                ))
            })?;
            decode_to_extents(
                &mut decoder,
                out,
                block_size,
                operation,
                io_buf,
                token,
                "REPLACE_ZSTD",
                index,
            )
        }
        // validate_operations отсекает остальные типы до начала распаковки.
        other => Err(MagicError::UnsupportedFormat(format!(
            "Operation {} uses unsupported operation type {}",
            index,
            other.label()
        ))),
    }
}

fn operation_data_start(
    data_offset: u64,
    payload_len: u64,
    operation: &InstallOperation,
    index: usize,
    codec: &str,
) -> Result<u64> {
    let start = data_offset
        .checked_add(operation.data_offset)
        .ok_or_else(|| {
            MagicError::CorruptedData(format!(
                "Operation {} ({}): data offset overflows",
                index, codec
            ))
        })?;
    let end = start.checked_add(operation.data_length).ok_or_else(|| {
        MagicError::CorruptedData(format!(
            "Operation {} ({}): data length overflows",
            index, codec
        ))
    })?;
    if end > payload_len {
        return Err(MagicError::CorruptedData(format!(
            "Operation {} ({}): data range {}..{} is outside payload ({} bytes)",
            index, codec, start, end, payload_len
        )));
    }
    Ok(start)
}

#[allow(clippy::too_many_arguments)]
fn decode_to_extents<R: Read>(
    decoder: &mut R,
    out: &mut File,
    block_size: u64,
    operation: &InstallOperation,
    io_buf: &mut [u8],
    token: &CancelToken,
    codec: &str,
    index: usize,
) -> Result<()> {
    let capacity = extents_capacity(&operation.dst_extents, block_size, index)?;
    let expected = operation.dst_length.unwrap_or(capacity);
    if expected > capacity {
        return Err(MagicError::CorruptedData(format!(
            "Operation {} ({}): dst_length {} exceeds destination extents capacity {}",
            index, codec, expected, capacity
        )));
    }
    write_exact_to_extents(
        decoder,
        out,
        &operation.dst_extents,
        block_size,
        expected,
        io_buf,
        token,
        codec,
        index,
    )
}

#[allow(clippy::too_many_arguments)]
fn write_exact_to_extents<R: Read>(
    reader: &mut R,
    out: &mut File,
    extents: &[Extent],
    block_size: u64,
    expected: u64,
    buf: &mut [u8],
    token: &CancelToken,
    codec: &str,
    index: usize,
) -> Result<()> {
    let capacity = extents_capacity(extents, block_size, index)?;
    if expected > capacity {
        return Err(MagicError::CorruptedData(format!(
            "Operation {} ({}): expected {} bytes, destination extents hold {}",
            index, codec, expected, capacity
        )));
    }

    let mut remaining = expected;
    'outer: for extent in extents {
        if remaining == 0 {
            break;
        }
        let (start, len) = checked_extent_bounds(extent, block_size, index)?;
        if len == 0 {
            continue;
        }
        out.seek(SeekFrom::Start(start)).map_err(|e| {
            MagicError::WriteError(format!(
                "Operation {} ({}): cannot seek output: {}",
                index, codec, e
            ))
        })?;

        let mut extent_left = len;
        while extent_left > 0 && remaining > 0 {
            token.check()?;
            let want = remaining.min(extent_left).min(buf.len() as u64) as usize;
            let read = match reader.read(&mut buf[..want]) {
                Ok(0) => break 'outer,
                Ok(n) => n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {
                    token.check()?;
                    continue;
                }
                Err(e) => {
                    if token.is_cancelled() {
                        return Err(token.check().unwrap_err());
                    }
                    return Err(MagicError::ExtractError(format!(
                        "Operation {} ({}): read failed: {}",
                        index, codec, e
                    )));
                }
            };
            out.write_all(&buf[..read]).map_err(|e| {
                MagicError::WriteError(format!(
                    "Operation {} ({}): write failed: {}",
                    index, codec, e
                ))
            })?;
            remaining -= read as u64;
            extent_left -= read as u64;
        }
    }

    if remaining > 0 {
        return Err(MagicError::CorruptedData(format!(
            "Operation {} ({}): decoded {} bytes, expected {}",
            index,
            codec,
            expected - remaining,
            expected
        )));
    }

    // Дочитываем декодер до конца: так проверяются контрольные суммы
    // сжатого потока и отсутствие лишних данных сверх dst_extents.
    loop {
        token.check()?;
        match reader.read(&mut buf[..1]) {
            Ok(0) => break,
            Ok(_) => {
                return Err(MagicError::CorruptedData(format!(
                    "Operation {} ({}): data exceeds expected {} bytes",
                    index, codec, expected
                )))
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => {
                if token.is_cancelled() {
                    return Err(token.check().unwrap_err());
                }
                return Err(MagicError::ExtractError(format!(
                    "Operation {} ({}): decompression failed: {}",
                    index, codec, e
                )));
            }
        }
    }

    Ok(())
}

/// Ограниченный диапазон `payload.bin` с позиционным чтением.
struct PayloadRange<'a> {
    file: &'a File,
    pos: u64,
    end: u64,
    token: &'a CancelToken,
}

impl<'a> PayloadRange<'a> {
    fn new(file: &'a File, start: u64, len: u64, token: &'a CancelToken) -> Self {
        Self {
            file,
            pos: start,
            end: start.saturating_add(len),
            token,
        }
    }
}

impl Read for PayloadRange<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.token.is_cancelled() {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "payload extraction cancelled",
            ));
        }
        if buf.is_empty() {
            return Ok(0);
        }
        let remaining = self.end.saturating_sub(self.pos);
        if remaining == 0 {
            return Ok(0);
        }
        let want = usize::try_from(remaining)
            .unwrap_or(usize::MAX)
            .min(buf.len());
        let read = read_at(self.file, &mut buf[..want], self.pos)?;
        self.pos += read as u64;
        Ok(read)
    }
}

fn read_at(file: &File, buf: &mut [u8], offset: u64) -> io::Result<usize> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::FileExt;
        file.read_at(buf, offset)
    }

    #[cfg(windows)]
    {
        use std::os::windows::fs::FileExt;
        file.seek_read(buf, offset)
    }

    #[cfg(not(any(unix, windows)))]
    {
        let mut clone = file.try_clone()?;
        clone.seek(SeekFrom::Start(offset))?;
        clone.read(buf)
    }
}
