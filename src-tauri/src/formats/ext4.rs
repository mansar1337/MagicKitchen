//! EXT4 filesystem format.

use crate::error::Result;
use binrw::BinRead;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

const EXT_MAGIC: u16 = 0xEF53;
const EXT_MAGIC_OFFSET: u64 = 0x438;
const SUPERBLOCK_OFFSET: u64 = 0x400;

const COMPAT_HAS_JOURNAL: u32 = 0x0004;
const INCOMPAT_EXTENTS: u32 = 0x0040;
const INCOMPAT_64BIT: u32 = 0x0080;
const INCOMPAT_FLEX_BG: u32 = 0x0200;

#[derive(Debug, BinRead)]
#[br(little)]
pub struct ExtSuperblock {
    pub s_inodes_count: u32,
    pub s_blocks_count: u32,
    pub s_r_blocks_count: u32,
    pub s_free_blocks_count: u32,
    pub s_free_inodes_count: u32,
    pub s_first_data_block: u32,
    pub s_log_block_size: u32,
    pub s_log_frag_size: u32,
    pub s_blocks_per_group: u32,
    pub s_frags_per_group: u32,
    pub s_inodes_per_group: u32,
    pub s_mtime: u32,
    pub s_wtime: u32,
    pub s_mnt_count: u16,
    pub s_max_mnt_count: u16,
    pub s_magic: u16,
    pub s_state: u16,
    pub s_errors: u16,
    pub s_minor_rev_level: u16,
    pub s_lastcheck: u32,
    pub s_checkinterval: u32,
    pub s_creator_os: u32,
    pub s_rev_level: u32,
    pub s_def_resuid: u16,
    pub s_def_resgid: u16,
    pub s_first_ino: u32,
    pub s_inode_size: u16,
    pub s_block_group_nr: u16,
    pub s_feature_compat: u32,
    pub s_feature_incompat: u32,
    pub s_feature_ro_compat: u32,
    pub s_uuid: [u8; 16],
    pub s_volume_name: [u8; 16],
    pub s_last_mounted: [u8; 64],
    pub s_algo_bitmap: u32,
    pub s_prealloc_blocks: u8,
    pub s_prealloc_dir_blocks: u8,
    pub s_reserved_gdt_blocks: u16,
    pub s_journal_uuid: [u8; 16],
    pub s_journal_inum: u32,
    pub s_journal_dev: u32,
    pub s_last_orphan: u32,
    pub s_hash_seed: [u32; 4],
    pub s_def_hash_version: u8,
    pub s_jnl_backup_type: u8,
    pub s_desc_size: u16,
    pub s_default_mount_opts: u32,
    pub s_first_meta_bg: u32,
    pub s_mkfs_time: u32,
    pub s_jnl_blocks: [u32; 17],
    pub s_blocks_count_hi: u32,
    pub s_r_blocks_count_hi: u32,
    pub s_free_blocks_count_hi: u32,
    pub s_min_extra_isize: u16,
    pub s_want_extra_isize: u16,
    pub s_flags: u32,
    pub s_raid_stride: u16,
    pub s_mmp_update_interval: u16,
    pub s_mmp_block: u64,
    pub s_raid_stripe_width: u32,
    pub s_log_groups_per_flex: u8,
    pub s_checksum_type: u8,
    pub s_encryption_level: u8,
    pub s_reserved_pad: u8,
    pub s_kbytes_written: u64,
    pub s_snapshot_inum: u32,
    pub s_snapshot_id: u32,
    pub s_snapshot_r_blocks_count: u64,
    pub s_snapshot_list: u32,
    pub s_error_count: u32,
    pub s_first_error_time: u32,
    pub s_first_error_ino: u32,
    pub s_first_error_block: u64,
    pub s_first_error_func: [u8; 32],
    pub s_mount_opts: [u8; 64],
    pub s_lastcheck_hi: u32,
    pub s_reserved: [u8; 96],
}

impl ExtSuperblock {
    pub fn block_size(&self) -> u32 {
        1024u32 << self.s_log_block_size
    }

    pub fn is_ext4(&self) -> bool {
        self.s_feature_incompat & INCOMPAT_EXTENTS != 0
            || self.s_feature_incompat & INCOMPAT_64BIT != 0
            || self.s_feature_incompat & INCOMPAT_FLEX_BG != 0
    }

    pub fn is_ext3(&self) -> bool {
        self.s_feature_compat & COMPAT_HAS_JOURNAL != 0
    }

    pub fn version(&self) -> &'static str {
        if self.is_ext4() {
            "EXT4"
        } else if self.is_ext3() {
            "EXT3"
        } else {
            "EXT2"
        }
    }
}

pub fn is_ext(path: &Path) -> Result<bool> {
    let mut file = File::open(path)?;
    file.seek(SeekFrom::Start(EXT_MAGIC_OFFSET))?;
    let mut magic = [0u8; 2];
    Ok(file.read_exact(&mut magic).is_ok() && u16::from_le_bytes(magic) == EXT_MAGIC)
}

pub fn read_superblock(path: &Path) -> Result<ExtSuperblock> {
    let mut file = File::open(path)?;
    file.seek(SeekFrom::Start(SUPERBLOCK_OFFSET))?;
    let sb = ExtSuperblock::read(&mut file)?;
    if sb.s_magic != EXT_MAGIC {
        return Err(crate::error::MagicError::InvalidSignature(
            "Invalid EXT magic".into(),
        ));
    }
    Ok(sb)
}
