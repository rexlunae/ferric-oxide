//! The superblock fields `ext4d` reads itself: block size, block and inode counts, and the
//! volume's free space, for `statvfs`.
//!
//! Written from "The Super Block" in "Ext4 Disk Layout" on the ext4 wiki at kernel.org
//! (<https://ext4.wiki.kernel.org/index.php/Ext4_Disk_Layout#The_Super_Block>). The
//! superblock is 1024 bytes at byte 1024 of the volume, little-endian:
//!
//! | Offset | Size | Field |
//! | --- | --- | --- |
//! | 0x0 | 4 | `s_inodes_count` |
//! | 0x4 | 4 | `s_blocks_count_lo` |
//! | 0x8 | 4 | `s_r_blocks_count_lo` (reserved for the superuser) |
//! | 0xC | 4 | `s_free_blocks_count_lo` |
//! | 0x10 | 4 | `s_free_inodes_count` |
//! | 0x18 | 4 | `s_log_block_size`: the block size is `2 ^ (10 + s_log_block_size)` |
//! | 0x38 | 2 | `s_magic`, 0xEF53 |
//! | 0x5C | 4 | `s_feature_compat`; 0x4 is `COMPAT_HAS_JOURNAL` |
//! | 0x60 | 4 | `s_feature_incompat`; 0x4 is `INCOMPAT_RECOVER` (the journal needs replaying), 0x80 is `INCOMPAT_64BIT` |
//! | 0x150 | 4 | `s_blocks_count_hi` (with `INCOMPAT_64BIT`) |
//! | 0x154 | 4 | `s_r_blocks_count_hi` (with `INCOMPAT_64BIT`) |
//! | 0x158 | 4 | `s_free_blocks_count_hi` (with `INCOMPAT_64BIT`) |
//!
//! The ext4 reader checks the rest (features, checksums) when it loads the volume.

use thiserror::Error;

use crate::wire::wire_record;

pub(crate) mod recovery;

/// Where the superblock starts on the volume.
pub const OFFSET: u64 = 1024;
/// The superblock's size in bytes.
pub const SIZE: usize = 1024;
/// `s_magic`.
pub const MAGIC: u16 = 0xEF53;
/// `INCOMPAT_64BIT` in `s_feature_incompat`: block counts have high halves.
pub(crate) const INCOMPAT_64BIT: u32 = 0x80;
/// `COMPAT_HAS_JOURNAL` in `s_feature_compat`: the volume has a journal.
pub(crate) const COMPAT_HAS_JOURNAL: u32 = 0x4;
/// `INCOMPAT_RECOVER` in `s_feature_incompat`: the journal needs replaying.
pub(crate) const INCOMPAT_RECOVER: u32 = 0x4;
/// The largest `s_log_block_size` the format allows (64 KiB blocks).
const MAX_LOG_BLOCK_SIZE: u32 = 6;

wire_record!(
    /// The superblock's native fields, with the byte offsets of "The Super Block" in
    /// "Ext4 Disk Layout". Fields this crate does not use keep their bytes in padding.
    pub(crate) struct Superblock, SuperblockWire, SIZE,
    [],
    {
        inodes_count: u32,                                  // 0x000
        blocks_count_lo: u32,                               // 0x004
        reserved_blocks_count_lo: u32,                      // 0x008
        free_blocks_count_lo: u32,                          // 0x00C
        free_inodes_count: u32,                             // 0x010
        first_data_block: u32,                              // 0x014
        log_block_size: u32,                                // 0x018
        pad_01c: [u8; 4],                                   // 0x01C
        blocks_per_group: u32,                              // 0x020
        pad_024: [u8; 4],                                   // 0x024
        inodes_per_group: u32,                              // 0x028
        pad_02c: [u8; 12],                                  // 0x02C
        magic: u16,                                         // 0x038
        pad_03a: [u8; 14],                                  // 0x03A
        creator_os: u32,                                    // 0x048
        rev_level: u32,                                     // 0x04C
        pad_050: [u8; 4],                                   // 0x050
        first_ino: u32,                                     // 0x054
        inode_size: u16,                                    // 0x058
        pad_05a: [u8; 2],                                   // 0x05A
        feature_compat: u32,                                // 0x05C
        feature_incompat: u32,                              // 0x060
        feature_ro_compat: u32,                             // 0x064
        uuid: [u8; 16],                                     // 0x068
        pad_078: [u8; 86],                                  // 0x078
        reserved_gdt_blocks: u16,                           // 0x0CE
        pad_0d0: [u8; 16],                                  // 0x0D0
        journal_inode: u32,                                 // 0x0E0
        pad_0e4: [u8; 25],                                  // 0x0E4
        jnl_backup_type: u8,                                // 0x0FD
        desc_size: u16,                                     // 0x0FE
        pad_100: [u8; 4],                                   // 0x100
        first_meta_bg: u32,                                 // 0x104
        pad_108: [u8; 4],                                   // 0x108
        journal_backup: [u8; 68],                           // 0x10C
        blocks_count_hi: u32,                               // 0x150
        reserved_blocks_count_hi: u32,                      // 0x154
        free_blocks_count_hi: u32,                          // 0x158
        min_extra_isize: u16,                               // 0x15C
        pad_15e: [u8; 238],                                 // 0x15E
        backup_group_0: u32,                                // 0x24C
        backup_group_1: u32,                                // 0x250
        pad_254: [u8; 28],                                  // 0x254
        checksum_seed: u32,                                 // 0x270
        pad_274: [u8; 392],                                 // 0x274
        checksum: u32,                                      // 0x3FC
    }
);

/// Why the superblock was refused.
#[derive(Debug, Error, PartialEq, Eq)]
#[non_exhaustive]
pub enum SuperblockError {
    /// `s_magic` is not 0xEF53: this is not an ext2, ext3 or ext4 volume.
    #[error("not an ext4 file system (magic {found:#06x}, expected 0xef53)")]
    BadMagic {
        /// The value found.
        found: u16,
    },
    /// `s_log_block_size` gives a block size the format does not allow.
    #[error("unsupported block size (s_log_block_size {log})")]
    BadBlockSize {
        /// The value found.
        log: u32,
    },
}

/// The volume's size and free space.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Geometry {
    /// The block size in bytes.
    pub block_size: u32,
    /// The number of blocks.
    pub blocks: u64,
    /// The number of free blocks.
    pub free_blocks: u64,
    /// The number of blocks reserved for the superuser.
    pub reserved_blocks: u64,
    /// The number of inodes.
    pub inodes: u32,
    /// The number of free inodes.
    pub free_inodes: u32,
}

impl Geometry {
    /// Reads the geometry from the superblock's bytes (the [`SIZE`] bytes at [`OFFSET`]).
    ///
    /// # Errors
    ///
    /// [`SuperblockError::BadMagic`] when the bytes are not an ext4 superblock, and
    /// [`SuperblockError::BadBlockSize`] when the block size is out of range.
    ///
    /// # Examples
    ///
    /// ```
    /// use ext4d::superblock::{Geometry, SIZE};
    ///
    /// let mut sb = [0u8; SIZE];
    /// sb[0x4..0x8].copy_from_slice(&[0x00, 0x10, 0x00, 0x00]); // s_blocks_count_lo = 4096
    /// sb[0x18..0x1c].copy_from_slice(&[2, 0, 0, 0]); // 4 KiB blocks
    /// sb[0x38..0x3a].copy_from_slice(&[0x53, 0xef]); // s_magic
    /// let geometry = Geometry::parse(&sb).expect("a superblock");
    /// assert_eq!((geometry.block_size, geometry.blocks), (4096, 4096));
    /// ```
    pub fn parse(sb: &[u8; SIZE]) -> Result<Self, SuperblockError> {
        let record = Superblock::read(sb).expect("the superblock is SIZE bytes");
        let magic = record.magic;
        if magic != MAGIC {
            return Err(SuperblockError::BadMagic { found: magic });
        }
        let log = record.log_block_size;
        if log > MAX_LOG_BLOCK_SIZE {
            return Err(SuperblockError::BadBlockSize { log });
        }
        let wide = record.feature_incompat & INCOMPAT_64BIT != 0;
        let count = |lo: u32, hi: u32| {
            let high = if wide { hi } else { 0 };
            u64::from(high) << 32 | u64::from(lo)
        };
        Ok(Self {
            block_size: 1024 << log,
            blocks: count(record.blocks_count_lo, record.blocks_count_hi),
            reserved_blocks: count(
                record.reserved_blocks_count_lo,
                record.reserved_blocks_count_hi,
            ),
            free_blocks: count(record.free_blocks_count_lo, record.free_blocks_count_hi),
            inodes: record.inodes_count,
            free_inodes: record.free_inodes_count,
        })
    }

    /// The geometry as the scheme ABI's `StatVfs`.
    pub fn to_statvfs(&self) -> syscall::data::StatVfs {
        syscall::data::StatVfs {
            f_bsize: self.block_size,
            f_blocks: self.blocks,
            f_bfree: self.free_blocks,
            f_bavail: self.available_blocks(),
        }
    }

    /// The blocks an unprivileged user may still allocate: the free blocks less the ones
    /// reserved for the superuser.
    pub const fn available_blocks(&self) -> u64 {
        self.free_blocks.saturating_sub(self.reserved_blocks)
    }
}

/// Whether the volume was not cleanly unmounted: it has a journal and `INCOMPAT_RECOVER`.
pub fn needs_recovery(sb: &[u8; SIZE]) -> bool {
    let record = Superblock::read(sb).expect("the superblock is SIZE bytes");
    record.feature_compat & COMPAT_HAS_JOURNAL != 0
        && record.feature_incompat & INCOMPAT_RECOVER != 0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn encode(record: Superblock) -> [u8; SIZE] {
        let mut sb = [0; SIZE];
        record.write(&mut sb).expect("the superblock is SIZE bytes");
        sb
    }

    fn superblock_record() -> Superblock {
        let mut record = Superblock::read(&[0; SIZE]).expect("a zero superblock");
        record.inodes_count = 1024;
        record.blocks_count_lo = 4096;
        record.reserved_blocks_count_lo = 204;
        record.free_blocks_count_lo = 2359;
        record.free_inodes_count = 806;
        record.blocks_count_hi = 1;
        record.free_blocks_count_hi = 2;
        record.magic = MAGIC;
        record
    }

    fn superblock() -> [u8; SIZE] {
        encode(superblock_record())
    }

    fn with(change: impl FnOnce(&mut Superblock)) -> [u8; SIZE] {
        let mut record = superblock_record();
        change(&mut record);
        encode(record)
    }

    #[test]
    fn reads_the_counts() {
        let g = Geometry::parse(&superblock()).expect("valid");
        assert_eq!(
            g,
            Geometry {
                block_size: 1024,
                blocks: 4096,
                free_blocks: 2359,
                reserved_blocks: 204,
                inodes: 1024,
                free_inodes: 806,
            }
        );
        assert_eq!(g.available_blocks(), 2155);
        let vfs = g.to_statvfs();
        assert_eq!(
            (vfs.f_bsize, vfs.f_blocks, vfs.f_bfree, vfs.f_bavail),
            (1024, 4096, 2359, 2155)
        );
    }

    #[test]
    fn high_halves_count_only_with_64bit() {
        let sb = with(|record| record.feature_incompat = INCOMPAT_64BIT);
        let g = Geometry::parse(&sb).expect("valid");
        assert_eq!(g.blocks, (1 << 32) | 4096);
        assert_eq!(g.free_blocks, (2 << 32) | 2359);
        assert_eq!(g.reserved_blocks, 204);
    }

    #[test]
    fn block_sizes_follow_the_log() {
        let sb = with(|record| record.log_block_size = 2);
        assert_eq!(Geometry::parse(&sb).map(|g| g.block_size), Ok(4096));
        let sb = with(|record| record.log_block_size = 7);
        assert_eq!(
            Geometry::parse(&sb),
            Err(SuperblockError::BadBlockSize { log: 7 })
        );
    }

    #[test]
    fn recovery_needs_a_journal_and_the_flag() {
        let mut sb = superblock();
        assert!(!needs_recovery(&sb));
        sb = with(|record| record.feature_incompat = INCOMPAT_RECOVER);
        assert!(!needs_recovery(&sb), "no journal");
        sb = with(|record| {
            record.feature_compat = COMPAT_HAS_JOURNAL;
            record.feature_incompat = INCOMPAT_RECOVER;
        });
        assert!(needs_recovery(&sb));
    }

    #[test]
    fn other_volumes_are_refused() {
        let mut sb = superblock();
        sb[0x38] = 0;
        assert_eq!(
            Geometry::parse(&sb),
            Err(SuperblockError::BadMagic { found: 0xef00 })
        );
    }

    #[test]
    fn superblock_fields_pin_the_little_endian_layout() {
        let mut sb = [0u8; SIZE];
        sb[0x00..0x04].copy_from_slice(&[0x00, 0x04, 0x00, 0x00]); // s_inodes_count 1024
        sb[0x04..0x08].copy_from_slice(&[0x00, 0x10, 0x00, 0x00]); // s_blocks_count_lo 4096
        sb[0x08..0x0C].copy_from_slice(&[0xCC, 0x00, 0x00, 0x00]); // s_r_blocks_count_lo 204
        sb[0x0C..0x10].copy_from_slice(&[0x37, 0x09, 0x00, 0x00]); // s_free_blocks_count_lo 2359
        sb[0x10..0x14].copy_from_slice(&[0x26, 0x03, 0x00, 0x00]); // s_free_inodes_count 806
        sb[0x14..0x18].copy_from_slice(&[0x01, 0x00, 0x00, 0x00]); // s_first_data_block 1
        sb[0x18..0x1C].copy_from_slice(&[0x02, 0x00, 0x00, 0x00]); // s_log_block_size 2
        sb[0x20..0x24].copy_from_slice(&[0x00, 0x20, 0x00, 0x00]); // s_blocks_per_group 8192
        sb[0x28..0x2C].copy_from_slice(&[0x00, 0x08, 0x00, 0x00]); // s_inodes_per_group 2048
        sb[0x38..0x3A].copy_from_slice(&[0x53, 0xEF]); // s_magic 0xEF53
        sb[0x48..0x4C].copy_from_slice(&[0x01, 0x00, 0x00, 0x00]); // s_creator_os Hurd
        sb[0x4C..0x50].copy_from_slice(&[0x01, 0x00, 0x00, 0x00]); // s_rev_level 1
        sb[0x54..0x58].copy_from_slice(&[0x0B, 0x00, 0x00, 0x00]); // s_first_ino 11
        sb[0x58..0x5A].copy_from_slice(&[0x00, 0x01]); // s_inode_size 256
        sb[0x5C..0x60].copy_from_slice(&[0x04, 0x00, 0x00, 0x00]); // s_feature_compat 4
        sb[0x60..0x64].copy_from_slice(&[0x80, 0x00, 0x00, 0x00]); // s_feature_incompat 0x80
        sb[0x64..0x68].copy_from_slice(&[0x00, 0x04, 0x00, 0x00]); // s_feature_ro_compat 0x400
        sb[0x68..0x78].copy_from_slice(&[1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16]);
        sb[0xCE..0xD0].copy_from_slice(&[0x03, 0x00]); // s_reserved_gdt_blocks 3
        sb[0xE0..0xE4].copy_from_slice(&[0x08, 0x00, 0x00, 0x00]); // s_journal_inum 8
        sb[0xFD] = 0x01; // s_jnl_backup_type 1
        sb[0xFE..0x100].copy_from_slice(&[0x40, 0x00]); // s_desc_size 64
        sb[0x104..0x108].copy_from_slice(&[0x02, 0x00, 0x00, 0x00]); // s_first_meta_bg 2
        for (i, byte) in sb[0x10C..0x150].iter_mut().enumerate() {
            *byte = i as u8; // s_jnl_blocks
        }
        sb[0x150..0x154].copy_from_slice(&[0x01, 0x00, 0x00, 0x00]); // s_blocks_count_hi 1
        sb[0x154..0x158].copy_from_slice(&[0x05, 0x00, 0x00, 0x00]); // s_r_blocks_count_hi 5
        sb[0x158..0x15C].copy_from_slice(&[0x02, 0x00, 0x00, 0x00]); // s_free_blocks_count_hi 2
        sb[0x15C..0x15E].copy_from_slice(&[0x20, 0x00]); // s_min_extra_isize 32
        sb[0x24C..0x250].copy_from_slice(&[0x03, 0x00, 0x00, 0x00]); // s_backup_bgs[0] 3
        sb[0x250..0x254].copy_from_slice(&[0x05, 0x00, 0x00, 0x00]); // s_backup_bgs[1] 5
        sb[0x270..0x274].copy_from_slice(&[0x78, 0x56, 0x34, 0x12]); // s_checksum_seed
        sb[0x3FC..0x400].copy_from_slice(&[0xEF, 0xBE, 0xAD, 0xDE]); // s_checksum

        let record = Superblock::read(&sb).expect("the superblock is SIZE bytes");
        assert_eq!(record.inodes_count, 1024);
        assert_eq!(record.blocks_count_lo, 4096);
        assert_eq!(record.reserved_blocks_count_lo, 204);
        assert_eq!(record.free_blocks_count_lo, 2359);
        assert_eq!(record.free_inodes_count, 806);
        assert_eq!(record.first_data_block, 1);
        assert_eq!(record.log_block_size, 2);
        assert_eq!(record.blocks_per_group, 8192);
        assert_eq!(record.inodes_per_group, 2048);
        assert_eq!(record.magic, 0xEF53);
        assert_eq!(record.creator_os, 1);
        assert_eq!(record.rev_level, 1);
        assert_eq!(record.first_ino, 11);
        assert_eq!(record.inode_size, 256);
        assert_eq!(record.feature_compat, 4);
        assert_eq!(record.feature_incompat, 0x80);
        assert_eq!(record.feature_ro_compat, 0x400);
        assert_eq!(
            record.uuid,
            [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16]
        );
        assert_eq!(record.reserved_gdt_blocks, 3);
        assert_eq!(record.journal_inode, 8);
        assert_eq!(record.jnl_backup_type, 1);
        assert_eq!(record.desc_size, 64);
        assert_eq!(record.first_meta_bg, 2);
        assert_eq!(&record.journal_backup[..4], &[0, 1, 2, 3]);
        assert_eq!(record.journal_backup[67], 67);
        assert_eq!(record.blocks_count_hi, 1);
        assert_eq!(record.reserved_blocks_count_hi, 5);
        assert_eq!(record.free_blocks_count_hi, 2);
        assert_eq!(record.min_extra_isize, 32);
        assert_eq!(record.backup_group_0, 3);
        assert_eq!(record.backup_group_1, 5);
        assert_eq!(record.checksum_seed, 0x1234_5678);
        assert_eq!(record.checksum, 0xDEAD_BEEF);

        let mut back = [0u8; SIZE];
        record
            .write(&mut back)
            .expect("the superblock is SIZE bytes");
        assert_eq!(back, sb);
        assert_eq!(size_of::<SuperblockWire>(), 1024);
        assert_eq!(
            core::mem::offset_of!(SuperblockWire, feature_incompat),
            0x60
        );
        assert_eq!(core::mem::offset_of!(SuperblockWire, checksum), 0x3FC);
    }
}
