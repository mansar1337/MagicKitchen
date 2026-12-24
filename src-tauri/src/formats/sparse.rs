//! Android Sparse Image format.

use crate::error::{MagicError, Result};
use binrw::{BinRead, BinWrite};
use std::fs::File;
use std::io::{BufWriter, Read, Seek, SeekFrom, Write};
use std::path::Path;

const SPARSE_MAGIC: u32 = 0xED26FF3A;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u16)]
pub enum ChunkType {
    Raw = 0xCAC1,
    Fill = 0xCAC2,
    Donut = 0xCAC3,
    Crc32 = 0xCAC4,
}

impl ChunkType {
    pub fn from_u16(value: u16) -> Option<Self> {
        match value {
            0xCAC1 => Some(ChunkType::Raw),
            0xCAC2 => Some(ChunkType::Fill),
            0xCAC3 => Some(ChunkType::Donut),
            0xCAC4 => Some(ChunkType::Crc32),
            _ => None,
        }
    }
}

#[derive(Debug, BinRead, BinWrite)]
#[brw(little)]
pub struct ChunkHeader {
    pub chunk_type: u16,
    pub reserved1: u16,
    pub chunk_sz: u32,
    pub total_sz: u32,
}

impl ChunkHeader {
    pub const SIZE: usize = 12;
}

#[derive(Debug, BinRead, BinWrite)]
#[brw(little)]
pub struct SparseHeader {
    pub magic: u32,
    pub major_version: u16,
    pub minor_version: u16,
    pub file_hdr_sz: u16,
    pub chunk_hdr_sz: u16,
    pub blk_sz: u32,
    pub total_blks: u32,
    pub total_chunks: u32,
    pub image_checksum: u32,
}

impl SparseHeader {
    pub const SIZE: usize = 28;
}

#[derive(Debug)]
pub struct Chunk {
    pub header: ChunkHeader,
    pub data: Vec<u8>,
}

#[derive(Debug)]
pub struct SparseImage {
    pub header: SparseHeader,
    pub chunks: Vec<Chunk>,
}

impl SparseImage {
    pub fn from_file(path: &Path) -> Result<Self> {
        let mut file = File::open(path)?;
        Self::from_reader(&mut file)
    }

    pub fn from_reader<R: Read + Seek>(reader: &mut R) -> Result<Self> {
        let header = SparseHeader::read(reader)?;

        if header.magic != SPARSE_MAGIC {
            return Err(MagicError::InvalidSignature(format!(
                "expected 0x{:08X}, got 0x{:08X}",
                SPARSE_MAGIC, header.magic
            )));
        }

        let file_hdr_sz = usize::from(header.file_hdr_sz);
        let chunk_hdr_sz = usize::from(header.chunk_hdr_sz);
        if file_hdr_sz < SparseHeader::SIZE || chunk_hdr_sz < ChunkHeader::SIZE {
            return Err(MagicError::CorruptedData(format!(
                "invalid sparse header sizes: file {}, chunk {}",
                file_hdr_sz, chunk_hdr_sz
            )));
        }
        if header.blk_sz == 0 || !header.blk_sz.is_power_of_two() {
            return Err(MagicError::CorruptedData(format!(
                "invalid sparse block size: {}",
                header.blk_sz
            )));
        }
        if file_hdr_sz > SparseHeader::SIZE {
            let mut extra = vec![0u8; file_hdr_sz - SparseHeader::SIZE];
            reader.read_exact(&mut extra)?;
        }

        let chunk_start = reader.stream_position()?;
        let end = reader.seek(SeekFrom::End(0))?;
        reader.seek(SeekFrom::Start(chunk_start))?;
        if u64::from(header.total_chunks) > (end - chunk_start) / chunk_hdr_sz as u64 {
            return Err(MagicError::CorruptedData(
                "sparse chunk count exceeds input length".into(),
            ));
        }
        let mut chunks = Vec::new();
        let mut blocks = 0u64;

        for _ in 0..header.total_chunks {
            crate::cancel::check()?;
            let chunk_header = ChunkHeader::read(reader)?;
            if (chunk_header.total_sz as usize) < chunk_hdr_sz {
                return Err(MagicError::CorruptedData(
                    "sparse chunk size is smaller than its header".into(),
                ));
            }
            if chunk_hdr_sz > ChunkHeader::SIZE {
                let mut extra = vec![0u8; chunk_hdr_sz - ChunkHeader::SIZE];
                reader.read_exact(&mut extra)?;
            }
            let data_size = chunk_header.total_sz as usize - chunk_hdr_sz;

            let chunk_type = ChunkType::from_u16(chunk_header.chunk_type).ok_or_else(|| {
                MagicError::CorruptedData(format!(
                    "Unknown chunk type: 0x{:04X}",
                    chunk_header.chunk_type
                ))
            })?;
            match chunk_type {
                ChunkType::Raw | ChunkType::Donut => {
                    let bytes = u64::from(chunk_header.chunk_sz)
                        .checked_mul(u64::from(header.blk_sz))
                        .ok_or_else(|| MagicError::CorruptedData("chunk size overflow".into()))?;
                    if chunk_type == ChunkType::Raw && data_size as u64 != bytes {
                        return Err(MagicError::CorruptedData(
                            "raw chunk payload size does not match block count".into(),
                        ));
                    }
                    if chunk_type == ChunkType::Donut && data_size != 0 {
                        return Err(MagicError::CorruptedData(
                            "donut chunk must not contain payload".into(),
                        ));
                    }
                    blocks = blocks
                        .checked_add(u64::from(chunk_header.chunk_sz))
                        .ok_or_else(|| MagicError::CorruptedData("block count overflow".into()))?;
                }
                ChunkType::Fill => {
                    if data_size != 4 {
                        return Err(MagicError::CorruptedData(
                            "fill chunk payload must be 4 bytes".into(),
                        ));
                    }
                    blocks = blocks
                        .checked_add(u64::from(chunk_header.chunk_sz))
                        .ok_or_else(|| MagicError::CorruptedData("block count overflow".into()))?;
                }
                ChunkType::Crc32 => {
                    if chunk_header.chunk_sz != 0 || data_size != 4 {
                        return Err(MagicError::CorruptedData(
                            "crc32 chunk must have zero blocks and 4 bytes".into(),
                        ));
                    }
                }
            }
            if blocks > u64::from(header.total_blks) {
                return Err(MagicError::CorruptedData(
                    "chunk blocks exceed sparse image size".into(),
                ));
            }
            let position = reader.stream_position()?;
            let end = reader.seek(SeekFrom::End(0))?;
            reader.seek(SeekFrom::Start(position))?;
            if (data_size as u64) > end.saturating_sub(position) {
                return Err(MagicError::CorruptedData(
                    "sparse chunk payload exceeds input length".into(),
                ));
            }
            let mut data = vec![0u8; data_size];
            reader.read_exact(&mut data)?;

            chunks.push(Chunk {
                header: chunk_header,
                data,
            });
        }

        if blocks != u64::from(header.total_blks) {
            return Err(MagicError::CorruptedData(format!(
                "chunk blocks {} do not match header total {}",
                blocks, header.total_blks
            )));
        }

        Ok(SparseImage { header, chunks })
    }

    pub fn output_size(&self) -> u64 {
        self.header.total_blks as u64 * self.header.blk_sz as u64
    }

    pub fn block_size(&self) -> u32 {
        self.header.blk_sz
    }

    pub fn unpack<W: Write>(&self, writer: &mut W) -> Result<()> {
        for chunk in &self.chunks {
            crate::cancel::check()?;
            match ChunkType::from_u16(chunk.header.chunk_type) {
                Some(ChunkType::Raw) => {
                    writer.write_all(&chunk.data)?;
                }
                Some(ChunkType::Fill) => {
                    if chunk.data.len() != 4 {
                        return Err(MagicError::CorruptedData(
                            "Fill chunk must be 4 bytes".into(),
                        ));
                    }
                    let fill_value = u32::from_le_bytes([
                        chunk.data[0],
                        chunk.data[1],
                        chunk.data[2],
                        chunk.data[3],
                    ]);
                    // Заполняем блок за раз: fill-чанк может покрывать
                    // сотни мегабайт, и побайтовая запись уходит в вечность.
                    let pattern = fill_value.to_le_bytes();
                    let block: Vec<u8> = (0..self.header.blk_sz as usize)
                        .map(|j| pattern[j % 4])
                        .collect();
                    for _ in 0..chunk.header.chunk_sz {
                        crate::cancel::check()?;
                        writer.write_all(&block)?;
                    }
                }
                Some(ChunkType::Donut) => {
                    let zeros = [0u8; 8192];
                    let mut remaining =
                        u64::from(chunk.header.chunk_sz) * u64::from(self.header.blk_sz);
                    while remaining > 0 {
                        crate::cancel::check()?;
                        let count = remaining.min(zeros.len() as u64) as usize;
                        writer.write_all(&zeros[..count])?;
                        remaining -= count as u64;
                    }
                }
                Some(ChunkType::Crc32) => {}
                None => {
                    return Err(MagicError::CorruptedData(format!(
                        "Unknown chunk type: 0x{:04X}",
                        chunk.header.chunk_type
                    )));
                }
            }
        }

        Ok(())
    }
}

pub fn is_sparse(path: &Path) -> Result<bool> {
    let mut file = File::open(path)?;
    let mut magic = [0u8; 4];
    Ok(file.read_exact(&mut magic).is_ok() && u32::from_le_bytes(magic) == SPARSE_MAGIC)
}

/// Читает только заголовок sparse-образа, не разбирая чанки.
pub fn read_sparse_header(path: &Path) -> Result<SparseHeader> {
    let mut file = File::open(path)?;
    read_sparse_header_from(&mut file)
}

fn read_sparse_header_from<R: Read + Seek>(reader: &mut R) -> Result<SparseHeader> {
    let header = SparseHeader::read(reader)?;
    if header.magic != SPARSE_MAGIC {
        return Err(MagicError::InvalidSignature(format!(
            "expected 0x{:08X}, got 0x{:08X}",
            SPARSE_MAGIC, header.magic
        )));
    }
    let file_hdr_sz = usize::from(header.file_hdr_sz);
    let chunk_hdr_sz = usize::from(header.chunk_hdr_sz);
    if file_hdr_sz < SparseHeader::SIZE || chunk_hdr_sz < ChunkHeader::SIZE {
        return Err(MagicError::CorruptedData(format!(
            "invalid sparse header sizes: file {}, chunk {}",
            file_hdr_sz, chunk_hdr_sz
        )));
    }
    if header.blk_sz == 0 || !header.blk_sz.is_power_of_two() {
        return Err(MagicError::CorruptedData(format!(
            "invalid sparse block size: {}",
            header.blk_sz
        )));
    }
    Ok(header)
}

/// Размер образа после разворачивания sparse-контейнера.
pub fn logical_size(path: &Path) -> Result<u64> {
    let header = read_sparse_header(path)?;
    u64::from(header.total_blks)
        .checked_mul(u64::from(header.blk_sz))
        .ok_or_else(|| MagicError::CorruptedData("sparse image size overflow".into()))
}

/// Читает диапазон логического (развёрнутого) образа, не записывая
/// гигабайты на диск. `false` означает, что диапазон выходит за размер
/// образа.
pub fn read_logical_range(path: &Path, offset: u64, out: &mut [u8]) -> Result<bool> {
    if out.is_empty() {
        return Ok(true);
    }
    let mut file = File::open(path)?;
    let header = read_sparse_header_from(&mut file)?;
    let file_hdr_sz = u64::from(header.file_hdr_sz);
    let chunk_hdr_sz = u64::from(header.chunk_hdr_sz);
    let blk_sz = u64::from(header.blk_sz);
    let total_size = u64::from(header.total_blks)
        .checked_mul(blk_sz)
        .ok_or_else(|| MagicError::CorruptedData("sparse image size overflow".into()))?;
    let Some(req_end) = offset.checked_add(out.len() as u64) else {
        return Ok(false);
    };
    if req_end > total_size {
        return Ok(false);
    }

    file.seek(SeekFrom::Current(
        (file_hdr_sz - SparseHeader::SIZE as u64) as i64,
    ))?;

    let mut logical_pos = 0u64;
    let mut filled = 0usize;

    for _ in 0..header.total_chunks {
        crate::cancel::check()?;
        let chunk_header = ChunkHeader::read(&mut file)?;
        if u64::from(chunk_header.total_sz) < chunk_hdr_sz {
            return Err(MagicError::CorruptedData(
                "sparse chunk size is smaller than its header".into(),
            ));
        }
        if chunk_hdr_sz > ChunkHeader::SIZE as u64 {
            file.seek(SeekFrom::Current(
                (chunk_hdr_sz - ChunkHeader::SIZE as u64) as i64,
            ))?;
        }
        let data_size = u64::from(chunk_header.total_sz) - chunk_hdr_sz;
        let payload_start = file.stream_position()?;
        let payload_end = payload_start
            .checked_add(data_size)
            .ok_or_else(|| MagicError::CorruptedData("sparse chunk offset overflow".into()))?;
        let chunk_type = ChunkType::from_u16(chunk_header.chunk_type).ok_or_else(|| {
            MagicError::CorruptedData(format!(
                "Unknown chunk type: 0x{:04X}",
                chunk_header.chunk_type
            ))
        })?;
        let blocks = u64::from(chunk_header.chunk_sz);

        let chunk_len = match chunk_type {
            ChunkType::Raw => {
                let bytes = blocks
                    .checked_mul(blk_sz)
                    .ok_or_else(|| MagicError::CorruptedData("chunk size overflow".into()))?;
                if data_size != bytes {
                    return Err(MagicError::CorruptedData(
                        "raw chunk payload size does not match block count".into(),
                    ));
                }
                bytes
            }
            ChunkType::Fill => {
                if data_size != 4 {
                    return Err(MagicError::CorruptedData(
                        "fill chunk payload must be 4 bytes".into(),
                    ));
                }
                blocks
                    .checked_mul(blk_sz)
                    .ok_or_else(|| MagicError::CorruptedData("chunk size overflow".into()))?
            }
            ChunkType::Donut => {
                if data_size != 0 {
                    return Err(MagicError::CorruptedData(
                        "donut chunk must not contain payload".into(),
                    ));
                }
                blocks
                    .checked_mul(blk_sz)
                    .ok_or_else(|| MagicError::CorruptedData("chunk size overflow".into()))?
            }
            ChunkType::Crc32 => {
                if blocks != 0 || data_size != 4 {
                    return Err(MagicError::CorruptedData(
                        "crc32 chunk must have zero blocks and 4 bytes".into(),
                    ));
                }
                0
            }
        };

        if chunk_len > 0 {
            let chunk_end = logical_pos
                .checked_add(chunk_len)
                .ok_or_else(|| MagicError::CorruptedData("logical size overflow".into()))?;
            let start = offset.max(logical_pos);
            let end = req_end.min(chunk_end);
            if start < end {
                let out_from = (start - offset) as usize;
                let out_to = (end - offset) as usize;
                let dst = &mut out[out_from..out_to];
                let rel = start - logical_pos;
                match chunk_type {
                    ChunkType::Raw => {
                        file.seek(SeekFrom::Start(payload_start + rel))?;
                        file.read_exact(dst)?;
                    }
                    ChunkType::Fill => {
                        let mut pattern = [0u8; 4];
                        file.seek(SeekFrom::Start(payload_start))?;
                        file.read_exact(&mut pattern)?;
                        let phase = (rel % 4) as usize;
                        for (i, b) in dst.iter_mut().enumerate() {
                            *b = pattern[(phase + i) % 4];
                        }
                    }
                    ChunkType::Donut => dst.fill(0),
                    ChunkType::Crc32 => {}
                }
                filled += dst.len();
            }
            logical_pos = chunk_end;
        }

        file.seek(SeekFrom::Start(payload_end))?;
        if filled == out.len() {
            return Ok(true);
        }
    }

    Ok(filled == out.len())
}

const EXPAND_COPY_CHUNK: usize = 64 * 1024;

fn write_repeated<W: Write>(writer: &mut W, pattern: &[u8; 4], mut remaining: u64) -> Result<()> {
    let mut buffer = vec![0u8; EXPAND_COPY_CHUNK];
    for (i, slot) in buffer.iter_mut().enumerate() {
        *slot = pattern[i % 4];
    }
    while remaining > 0 {
        crate::cancel::check()?;
        let take = remaining.min(buffer.len() as u64) as usize;
        writer.write_all(&buffer[..take])?;
        remaining -= take as u64;
    }
    Ok(())
}

fn write_zeros<W: Write>(writer: &mut W, mut remaining: u64) -> Result<()> {
    let zeros = vec![0u8; EXPAND_COPY_CHUNK];
    while remaining > 0 {
        crate::cancel::check()?;
        let take = remaining.min(zeros.len() as u64) as usize;
        writer.write_all(&zeros[..take])?;
        remaining -= take as u64;
    }
    Ok(())
}

/// Разворачивает sparse-образ в raw. Память ограничена одним буфером,
/// поэтому файлы на несколько гигабайт не читаются целиком.
pub fn expand_sparse(input: &Path, output: &Path) -> Result<()> {
    write_expanded(input, output, None)
}

/// Разворачивает только первые `max_bytes` логического образа: этого
/// достаточно `lpdump` для чтения метаданных, без копирования всего super.
pub fn expand_sparse_prefix(input: &Path, output: &Path, max_bytes: u64) -> Result<()> {
    write_expanded(input, output, Some(max_bytes))
}

fn write_expanded(input: &Path, output: &Path, limit: Option<u64>) -> Result<()> {
    let mut source = File::open(input)?;
    let header = read_sparse_header_from(&mut source)?;
    let file_hdr_sz = u64::from(header.file_hdr_sz);
    let chunk_hdr_sz = u64::from(header.chunk_hdr_sz);
    let blk_sz = u64::from(header.blk_sz);
    let total_size = u64::from(header.total_blks)
        .checked_mul(blk_sz)
        .ok_or_else(|| MagicError::CorruptedData("sparse image size overflow".into()))?;
    let target = limit.map(|l| l.min(total_size)).unwrap_or(total_size);
    let full = target == total_size;

    source.seek(SeekFrom::Current(
        (file_hdr_sz - SparseHeader::SIZE as u64) as i64,
    ))?;

    let mut writer = BufWriter::new(File::create(output)?);
    let mut written = 0u64;
    let mut total_blocks = 0u64;

    if target == 0 {
        writer.flush()?;
        return Ok(());
    }

    for _ in 0..header.total_chunks {
        crate::cancel::check()?;
        let chunk_header = ChunkHeader::read(&mut source)?;
        if u64::from(chunk_header.total_sz) < chunk_hdr_sz {
            return Err(MagicError::CorruptedData(
                "sparse chunk size is smaller than its header".into(),
            ));
        }
        if chunk_hdr_sz > ChunkHeader::SIZE as u64 {
            source.seek(SeekFrom::Current(
                (chunk_hdr_sz - ChunkHeader::SIZE as u64) as i64,
            ))?;
        }
        let data_size = u64::from(chunk_header.total_sz) - chunk_hdr_sz;
        let payload_start = source.stream_position()?;
        let payload_end = payload_start
            .checked_add(data_size)
            .ok_or_else(|| MagicError::CorruptedData("sparse chunk offset overflow".into()))?;
        let chunk_type = ChunkType::from_u16(chunk_header.chunk_type).ok_or_else(|| {
            MagicError::CorruptedData(format!(
                "Unknown chunk type: 0x{:04X}",
                chunk_header.chunk_type
            ))
        })?;
        let blocks = u64::from(chunk_header.chunk_sz);

        let chunk_len = match chunk_type {
            ChunkType::Raw => {
                let bytes = blocks
                    .checked_mul(blk_sz)
                    .ok_or_else(|| MagicError::CorruptedData("chunk size overflow".into()))?;
                if data_size != bytes {
                    return Err(MagicError::CorruptedData(
                        "raw chunk payload size does not match block count".into(),
                    ));
                }
                bytes
            }
            ChunkType::Fill => {
                if data_size != 4 {
                    return Err(MagicError::CorruptedData(
                        "fill chunk payload must be 4 bytes".into(),
                    ));
                }
                blocks
                    .checked_mul(blk_sz)
                    .ok_or_else(|| MagicError::CorruptedData("chunk size overflow".into()))?
            }
            ChunkType::Donut => {
                if data_size != 0 {
                    return Err(MagicError::CorruptedData(
                        "donut chunk must not contain payload".into(),
                    ));
                }
                blocks
                    .checked_mul(blk_sz)
                    .ok_or_else(|| MagicError::CorruptedData("chunk size overflow".into()))?
            }
            ChunkType::Crc32 => {
                if blocks != 0 || data_size != 4 {
                    return Err(MagicError::CorruptedData(
                        "crc32 chunk must have zero blocks and 4 bytes".into(),
                    ));
                }
                0
            }
        };

        if chunk_type != ChunkType::Crc32 {
            total_blocks = total_blocks
                .checked_add(blocks)
                .ok_or_else(|| MagicError::CorruptedData("block count overflow".into()))?;
            if total_blocks > u64::from(header.total_blks) {
                return Err(MagicError::CorruptedData(
                    "chunk blocks exceed sparse image size".into(),
                ));
            }
        }

        if chunk_len > 0 && written < target {
            let remaining_output = target - written;
            let take = chunk_len.min(remaining_output);
            match chunk_type {
                ChunkType::Raw => {
                    let mut remaining = take;
                    let mut buffer = [0u8; EXPAND_COPY_CHUNK];
                    while remaining > 0 {
                        crate::cancel::check()?;
                        let n = remaining.min(buffer.len() as u64) as usize;
                        source.read_exact(&mut buffer[..n])?;
                        writer.write_all(&buffer[..n])?;
                        remaining -= n as u64;
                    }
                }
                ChunkType::Fill => {
                    let mut pattern = [0u8; 4];
                    source.read_exact(&mut pattern)?;
                    write_repeated(&mut writer, &pattern, take)?;
                }
                ChunkType::Donut => {
                    write_zeros(&mut writer, take)?;
                }
                ChunkType::Crc32 => {}
            }
            written += take;
            if !full && written >= target {
                writer.flush()?;
                return Ok(());
            }
        }

        source.seek(SeekFrom::Start(payload_end))?;
    }

    writer.flush()?;
    if full && total_blocks != u64::from(header.total_blks) {
        return Err(MagicError::CorruptedData(format!(
            "chunk blocks {} do not match header total {}",
            total_blocks, header.total_blks
        )));
    }
    if written < target {
        return Err(MagicError::CorruptedData(format!(
            "sparse image ended at {} bytes, expected {}",
            written, target
        )));
    }
    Ok(())
}

pub fn create_sparse(
    input_path: &Path,
    output_path: &Path,
    block_size: u32,
) -> Result<SparseImage> {
    let header = create_sparse_file(input_path, output_path, block_size)?;
    // Чанки не держим в памяти: для больших разделов это сотни мегабайт.
    Ok(SparseImage {
        header,
        chunks: Vec::new(),
    })
}

/// Потоково пишет Android Sparse, не накапливая чанки в памяти.
pub fn create_sparse_file(
    input_path: &Path,
    output_path: &Path,
    block_size: u32,
) -> Result<SparseHeader> {
    if !block_size.is_power_of_two() || block_size < 4 {
        return Err(MagicError::UnsupportedFormat(format!(
            "sparse block size must be a power of two >= 4, got {}",
            block_size
        )));
    }

    let mut input = File::open(input_path)?;
    let file_size = input.metadata()?.len();
    let total_blocks = file_size.div_ceil(u64::from(block_size));
    if total_blocks > u32::MAX as u64 {
        return Err(MagicError::UnsupportedFormat(
            "sparse image exceeds the format's block count limit".into(),
        ));
    }

    let mut header = SparseHeader {
        magic: SPARSE_MAGIC,
        major_version: 1,
        minor_version: 0,
        file_hdr_sz: SparseHeader::SIZE as u16,
        chunk_hdr_sz: ChunkHeader::SIZE as u16,
        blk_sz: block_size,
        total_blks: total_blocks as u32,
        total_chunks: 0,
        image_checksum: 0,
    };

    let write_result = (|| -> Result<()> {
        let mut output = BufWriter::new(File::create(output_path)?);
        header.write(&mut output)?;

        let mut total_chunks = 0u32;
        let mut current_block: u64 = 0;

        while current_block < total_blocks {
            crate::cancel::check()?;
            let remaining_blocks = total_blocks - current_block;
            let chunk_blocks = remaining_blocks.min(256);

            let offset = current_block * u64::from(block_size);
            let size = usize::try_from(chunk_blocks * u64::from(block_size)).map_err(|_| {
                MagicError::UnsupportedFormat("sparse chunk is too large for this platform".into())
            })?;
            input.seek(SeekFrom::Start(offset))?;

            // Последний блок в файле может быть неполным, но chunk_sz обязан
            // считать целые блоки — поэтому недобор дописываем нулями.
            let mut data = vec![0u8; size];
            let available = (file_size - offset).min(size as u64) as usize;
            input.read_exact(&mut data[..available])?;

            let all_zero = data.iter().all(|&b| b == 0);

            let chunk_header = ChunkHeader {
                chunk_type: if all_zero {
                    ChunkType::Fill as u16
                } else {
                    ChunkType::Raw as u16
                },
                reserved1: 0,
                chunk_sz: chunk_blocks as u32,
                total_sz: (ChunkHeader::SIZE + if all_zero { 4 } else { data.len() }) as u32,
            };

            chunk_header.write(&mut output)?;

            if all_zero {
                output.write_all(&[0u8; 4])?;
            } else {
                output.write_all(&data)?;
            }

            total_chunks = total_chunks
                .checked_add(1)
                .ok_or_else(|| MagicError::CorruptedData("too many sparse chunks".into()))?;
            current_block += chunk_blocks;
        }

        header.total_chunks = total_chunks;
        output.flush()?;
        let mut file = output
            .into_inner()
            .map_err(|e| MagicError::Io(e.to_string()))?;
        file.seek(SeekFrom::Start(0))?;
        header.write(&mut file)?;
        file.flush()?;
        Ok(())
    })();

    if let Err(err) = write_result {
        let _ = std::fs::remove_file(output_path);
        return Err(err);
    }

    Ok(header)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn image(chunk: ChunkHeader, payload: &[u8], file_extra: &[u8], chunk_extra: &[u8]) -> Vec<u8> {
        let mut bytes = Cursor::new(Vec::new());
        SparseHeader {
            magic: SPARSE_MAGIC,
            major_version: 1,
            minor_version: 0,
            file_hdr_sz: (SparseHeader::SIZE + file_extra.len()) as u16,
            chunk_hdr_sz: (ChunkHeader::SIZE + chunk_extra.len()) as u16,
            blk_sz: 4,
            total_blks: 1,
            total_chunks: 1,
            image_checksum: 0,
        }
        .write(&mut bytes)
        .unwrap();
        bytes.write_all(file_extra).unwrap();
        chunk.write(&mut bytes).unwrap();
        bytes.write_all(chunk_extra).unwrap();
        bytes.write_all(payload).unwrap();
        bytes.into_inner()
    }

    #[test]
    fn reads_extended_headers() {
        let bytes = image(
            ChunkHeader {
                chunk_type: ChunkType::Raw as u16,
                reserved1: 0,
                chunk_sz: 1,
                total_sz: 18,
            },
            b"data",
            &[1, 2],
            &[3, 4],
        );
        let parsed = SparseImage::from_reader(&mut Cursor::new(bytes)).unwrap();
        let mut out = Vec::new();
        parsed.unpack(&mut out).unwrap();
        assert_eq!(out, b"data");
    }

    #[test]
    fn rejects_short_chunk_header_without_panicking() {
        let bytes = image(
            ChunkHeader {
                chunk_type: ChunkType::Raw as u16,
                reserved1: 0,
                chunk_sz: 1,
                total_sz: 0,
            },
            b"",
            &[],
            &[],
        );
        assert!(matches!(
            SparseImage::from_reader(&mut Cursor::new(bytes)),
            Err(MagicError::CorruptedData(_))
        ));
    }

    #[test]
    fn rejects_mismatched_raw_chunk() {
        let bytes = image(
            ChunkHeader {
                chunk_type: ChunkType::Raw as u16,
                reserved1: 0,
                chunk_sz: 1,
                total_sz: 12,
            },
            b"",
            &[],
            &[],
        );
        assert!(matches!(
            SparseImage::from_reader(&mut Cursor::new(bytes)),
            Err(MagicError::CorruptedData(_))
        ));
    }

    #[test]
    fn creator_returns_correct_chunk_count() {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("input.img");
        let output = dir.path().join("output.img");
        std::fs::write(&input, b"data").unwrap();
        let created = create_sparse(&input, &output, 4).unwrap();
        assert_eq!(created.header.total_chunks, 1);
        assert_eq!(
            SparseImage::from_file(&output).unwrap().header.total_chunks,
            1
        );
    }

    #[test]
    fn reads_ranges_and_expands_prefixes() {
        let dir = tempfile::tempdir().unwrap();
        let raw = dir.path().join("source.raw");
        let sparse = dir.path().join("source.simg");
        let data: Vec<u8> = (0..64 * 1024)
            .map(|i| {
                if (4096..8192).contains(&i) {
                    (i % 251) as u8
                } else {
                    0
                }
            })
            .collect();
        std::fs::write(&raw, &data).unwrap();

        let header = create_sparse_file(&raw, &sparse, 4096).unwrap();
        assert_eq!(header.total_blks, 16);
        assert_eq!(logical_size(&sparse).unwrap(), data.len() as u64);

        let mut window = vec![0u8; 5000];
        assert!(read_logical_range(&sparse, 2000, &mut window).unwrap());
        assert_eq!(&window[..], &data[2000..7000]);

        let mut tail = [0u8; 10];
        assert!(!read_logical_range(&sparse, data.len() as u64 - 5, &mut tail).unwrap());

        let prefix = dir.path().join("prefix.raw");
        expand_sparse_prefix(&sparse, &prefix, 10000).unwrap();
        assert_eq!(std::fs::read(&prefix).unwrap(), data[..10000]);

        let full = dir.path().join("full.raw");
        expand_sparse(&sparse, &full).unwrap();
        assert_eq!(std::fs::read(&full).unwrap(), data);
    }
}
