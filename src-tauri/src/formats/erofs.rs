//! EROFS filesystem format.

use crate::error::Result;
use binrw::BinRead;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

const EROFS_MAGIC: u32 = 0xE0F5E1E2;
const EROFS_MAGIC_OFFSET: u64 = 0x400;

/// On-disk layout of the EROFS superblock (linux/fs/erofs/super.c).
#[derive(Debug, BinRead)]
#[br(little)]
pub struct ErofsSuperblock {
    pub s_magic: u32,
    pub s_checksum: u32,
    pub s_feature_compat: u32,
    pub s_blkszbits: u8,
    pub s_extslots: u8,
    pub s_root_nid: u16,
    pub s_inos: u64,
    pub s_build_time: u64,
    pub s_build_time_nsec: u32,
    pub s_blocks: u32,
    pub s_meta_blkaddr: u32,
    pub s_xattr_blkaddr: u32,
    pub s_uuid: [u8; 16],
    pub s_volume_name: [u8; 16],
    pub s_feature_incompat: u32,
    pub s_compr_alg: u16,
    pub s_extra_devices: u16,
    pub s_devt: u32,
    pub s_dirslots: u32,
    pub s_reserved: [u8; 92],
}

impl ErofsSuperblock {
    pub fn block_size(&self) -> u32 {
        1u32 << self.s_blkszbits
    }
}

pub fn is_erofs(path: &Path) -> Result<bool> {
    let mut file = File::open(path)?;
    file.seek(SeekFrom::Start(EROFS_MAGIC_OFFSET))?;
    let mut magic = [0u8; 4];
    Ok(file.read_exact(&mut magic).is_ok() && u32::from_le_bytes(magic) == EROFS_MAGIC)
}

pub fn read_superblock(path: &Path) -> Result<ErofsSuperblock> {
    let mut file = File::open(path)?;
    file.seek(SeekFrom::Start(EROFS_MAGIC_OFFSET))?;
    let sb = ErofsSuperblock::read(&mut file)?;
    Ok(sb)
}
