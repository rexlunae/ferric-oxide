//! The blocks of the log: the common header, descriptor tags, revoke records and commit
//! checksums.
//!
//! From "Block Header", "Descriptor Block", "Revocation Block" and "Commit Block" in "Ext4
//! Disk Layout". All fields are big-endian. Every metadata block starts with the 12-byte
//! header `h_magic`, `h_blocktype`, `h_sequence`.
//!
//! A descriptor block lists, from byte 12, one tag for each data block that follows it in
//! the log. A tag is, with version 3 checksums, `t_blocknr`, `t_flags`, `t_blocknr_high`,
//! `t_checksum` (4 bytes each); otherwise `t_blocknr` (4), `t_checksum` (2), `t_flags` (2) and,
//! with `INCOMPAT_64BIT`, `t_blocknr_high` (4). A tag without `SAME_UUID` is followed by a
//! 16-byte UUID. With version 2 or 3 checksums the block ends in a 4-byte tail checksum.
//!
//! With version 2 checksums a tag takes two bytes more than those fields, 10 bytes (14 with
//! `INCOMPAT_64BIT`), the last two zero. The layout does not say so; it was found in
//! descriptor blocks e2fsprogs 1.47 wrote, where the next tag (or the UUID) starts two
//! bytes after `t_flags` or `t_blocknr_high`, and `e2fsck` replays them. The unit test
//! `version_2_tags_from_e2fsprogs` holds such a block's bytes.
//!
//! A revoke block has `r_count`, the bytes used including the 16-byte header, at 0xC and
//! then block numbers of 4 bytes (8 with `INCOMPAT_64BIT`), and the same tail.
//!
//! A commit block keeps its version 2 or 3 checksum in `h_chksum[0]` at 0x10.
//!
//! The layouts are the big-endian `BlockHeader`, `TagV3`, `TagCompact`, `TagCompact64`,
//! `RevokeHeader`, `RevokeRecord32`, `RevokeRecord64` and `CommitBlock` simple_endian
//! records.

use alloc::vec::Vec;

use simple_endian::BigEndian;

use crate::MAGIC;
use crate::checksum::{crc32c, crc32c_without};
use crate::superblock::{ChecksumKind, Superblock};
use crate::wire::{read_u32, record, u32_bytes};

/// `h_blocktype` of a descriptor block.
pub(crate) const DESCRIPTOR: u32 = 1;
/// `h_blocktype` of a commit block.
pub(crate) const COMMIT: u32 = 2;
/// `h_blocktype` of a revoke block.
pub(crate) const REVOKE: u32 = 5;

/// The block's first four bytes were the magic number and were zeroed in the log.
pub(crate) const FLAG_ESCAPE: u32 = 0x1;
/// No UUID follows this tag.
pub(crate) const FLAG_SAME_UUID: u32 = 0x2;
/// This is the descriptor's last tag.
pub(crate) const FLAG_LAST_TAG: u32 = 0x8;

/// Where a commit block keeps its checksum.
pub(crate) const COMMIT_CHECKSUM_AT: usize = 0x10;
/// Where descriptor tags start, after the block header.
pub(crate) const TAGS_AT: usize = 12;
/// The length of the UUID that follows a tag without `SAME_UUID`.
pub(crate) const UUID_LEN: usize = 16;
/// Where revoke records start.
const REVOKE_RECORDS_AT: usize = 16;

record!(
    /// The 12-byte header at the start of every journal metadata block.
    BlockHeader,
    BlockHeaderWire,
    12,
    [],
    {
        magic: u32 = BigEndian<u32>,
        block_type: u32 = BigEndian<u32>,
        sequence: u32 = BigEndian<u32>,
    }
);

record!(
    /// A descriptor tag with version 3 checksums.
    TagV3,
    TagV3Wire,
    16,
    [],
    {
        blocknr: u32 = BigEndian<u32>,
        flags: u32 = BigEndian<u32>,
        blocknr_high: u32 = BigEndian<u32>,
        checksum: u32 = BigEndian<u32>,
    }
);

record!(
    /// The fixed fields of a compact descriptor tag (no `INCOMPAT_CSUM_V3`).
    TagCompact,
    TagCompactWire,
    8,
    [],
    {
        blocknr: u32 = BigEndian<u32>,
        checksum_flags: u32 = BigEndian<u32>,
    }
);

record!(
    /// The fixed fields of a 64-bit compact descriptor tag.
    TagCompact64,
    TagCompact64Wire,
    12,
    [],
    {
        blocknr: u32 = BigEndian<u32>,
        checksum_flags: u32 = BigEndian<u32>,
        blocknr_high: u32 = BigEndian<u32>,
    }
);

record!(
    /// The 16-byte revoke block header: block header and `r_count`.
    RevokeHeader,
    RevokeHeaderWire,
    16,
    [#[cfg(test)]],
    {
        magic: u32 = BigEndian<u32>,
        block_type: u32 = BigEndian<u32>,
        sequence: u32 = BigEndian<u32>,
        count: u32 = BigEndian<u32>,
    }
);

record!(
    /// One 32-bit revoke record.
    RevokeRecord32,
    RevokeRecord32Wire,
    4,
    [#[cfg(test)]],
    {
        block: u32 = BigEndian<u32>,
    }
);

record!(
    /// One 64-bit revoke record (`INCOMPAT_64BIT`).
    RevokeRecord64,
    RevokeRecord64Wire,
    8,
    [#[cfg(test)]],
    {
        block: u64 = BigEndian<u64>,
    }
);

record!(
    /// The fixed fields of a commit block, through `h_commit_nsec`.
    CommitBlock,
    CommitBlockWire,
    64,
    [],
    {
        magic: u32 = BigEndian<u32>,
        block_type: u32 = BigEndian<u32>,
        sequence: u32 = BigEndian<u32>,
        checksum_type: u8 = u8,
        checksum_size: u8 = u8,
        padding: [u8; 2] = [u8; 2],
        checksum: [u32; 8] = [BigEndian<u32>; 8],
        commit_sec: u64 = BigEndian<u64>,
        commit_nsec: u32 = BigEndian<u32>,
        reserved: [u8; 4] = [u8; 4],
    }
);

const _: () = {
    assert!(BlockHeader::LEN == TAGS_AT);
    assert!(core::mem::offset_of!(BlockHeaderWire, magic) == 0);
    assert!(core::mem::offset_of!(BlockHeaderWire, block_type) == 4);
    assert!(core::mem::offset_of!(BlockHeaderWire, sequence) == 8);

    assert!(core::mem::offset_of!(TagV3Wire, blocknr) == 0);
    assert!(core::mem::offset_of!(TagV3Wire, flags) == 4);
    assert!(core::mem::offset_of!(TagV3Wire, blocknr_high) == 8);
    assert!(core::mem::offset_of!(TagV3Wire, checksum) == 12);

    assert!(core::mem::offset_of!(TagCompactWire, blocknr) == 0);
    assert!(core::mem::offset_of!(TagCompactWire, checksum_flags) == 4);

    assert!(core::mem::offset_of!(TagCompact64Wire, blocknr) == 0);
    assert!(core::mem::offset_of!(TagCompact64Wire, checksum_flags) == 4);
    assert!(core::mem::offset_of!(TagCompact64Wire, blocknr_high) == 8);

    assert!(RevokeHeader::LEN == REVOKE_RECORDS_AT);
    assert!(core::mem::offset_of!(RevokeHeaderWire, count) == 0xC);

    assert!(core::mem::offset_of!(CommitBlockWire, checksum_type) == 0xC);
    assert!(core::mem::offset_of!(CommitBlockWire, checksum_size) == 0xD);
    assert!(core::mem::offset_of!(CommitBlockWire, padding) == 0xE);
    assert!(core::mem::offset_of!(CommitBlockWire, checksum) == COMMIT_CHECKSUM_AT);
    assert!(core::mem::offset_of!(CommitBlockWire, commit_sec) == 0x30);
    assert!(core::mem::offset_of!(CommitBlockWire, commit_nsec) == 0x38);
    assert!(core::mem::offset_of!(CommitBlockWire, reserved) == 0x3C);
    assert!(CommitBlock::LEN == 0x40);
};

/// A metadata block's header, when it has the magic number.
pub(crate) fn header(block: &[u8]) -> Option<(u32, u32)> {
    let header = BlockHeader::read(block)?;
    (header.magic == MAGIC).then_some((header.block_type, header.sequence))
}

/// One descriptor tag: the file-system block its data block belongs at.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Tag {
    pub(crate) target: u64,
    pub(crate) escaped: bool,
    /// `t_checksum`, 16 bits wide (version 2) or 32 (version 3).
    pub(crate) checksum: u32,
}

/// The bytes at the end of a descriptor or revoke block that hold its checksum, if any.
pub(crate) fn tail_len(sb: &Superblock) -> usize {
    if sb.checksum().is_crc32c() { 4 } else { 0 }
}

/// Whether a descriptor or revoke block's tail checksum matches (or there is none).
pub(crate) fn tail_ok(block: &[u8], sb: &Superblock) -> bool {
    if !sb.checksum().is_crc32c() {
        return true;
    }
    let at = block.len() - 4;
    read_u32(&block[at..]) == Some(crc32c_without(&[sb.uuid()], block, at))
}

/// Whether a commit block's checksum matches (or there is none this crate verifies).
pub(crate) fn commit_ok(block: &[u8], sb: &Superblock) -> bool {
    if !sb.checksum().is_crc32c() {
        return true;
    }
    let Some(commit) = CommitBlock::read(block) else {
        return false;
    };
    commit.checksum[0] == crc32c_without(&[sb.uuid()], block, COMMIT_CHECKSUM_AT)
}

/// The bytes one descriptor tag takes, not counting a UUID after it.
pub(crate) fn tag_size(sb: &Superblock) -> usize {
    let v2_padding = if sb.checksum() == ChecksumKind::V2 {
        2
    } else {
        0
    };
    match (sb.checksum() == ChecksumKind::V3, sb.is_64bit()) {
        (true, _) => 16,
        (false, true) => 12 + v2_padding,
        (false, false) => 8 + v2_padding,
    }
}

/// The tags of a descriptor block, in order. Parsing stops at `LAST_TAG` or where the next
/// tag would run into the tail.
pub(crate) fn tags(block: &[u8], sb: &Superblock) -> Vec<Tag> {
    let v3 = sb.checksum() == ChecksumKind::V3;
    let size = tag_size(sb);
    let end = block.len() - tail_len(sb);
    let mut tags = Vec::new();
    let mut at = TAGS_AT;
    while at + size <= end {
        let (low, flags, high, checksum) = if v3 {
            let tag = TagV3::read(&block[at..]).expect("a version 3 tag fits inside the block");
            (tag.blocknr, tag.flags, tag.blocknr_high, tag.checksum)
        } else if sb.is_64bit() {
            let tag = TagCompact64::read(&block[at..])
                .expect("a 64-bit compact tag fits inside the block");
            (
                tag.blocknr,
                tag.checksum_flags & 0xFFFF,
                tag.blocknr_high,
                tag.checksum_flags >> 16,
            )
        } else {
            let tag = TagCompact::read(&block[at..]).expect("a compact tag fits inside the block");
            (
                tag.blocknr,
                tag.checksum_flags & 0xFFFF,
                0,
                tag.checksum_flags >> 16,
            )
        };
        let high = if sb.is_64bit() { high } else { 0 };
        tags.push(Tag {
            target: u64::from(high) << 32 | u64::from(low),
            escaped: flags & FLAG_ESCAPE != 0,
            checksum,
        });
        at += size;
        if flags & FLAG_SAME_UUID == 0 {
            at += UUID_LEN;
        }
        if flags & FLAG_LAST_TAG != 0 {
            break;
        }
    }
    tags
}

/// Writes `tag` at `at` in a descriptor block, the inverse of [`tags`]: `flags` are the
/// `SAME_UUID` and `LAST_TAG` bits, and `ESCAPE` is added from the tag. The high half of the
/// block number is dropped without `INCOMPAT_64BIT`, and the checksum is cut to 16 bits
/// without version 3 checksums; the caller checks both fit.
pub(crate) fn put_tag(block: &mut [u8], at: usize, sb: &Superblock, tag: &Tag, flags: u32) {
    let flags = flags | if tag.escaped { FLAG_ESCAPE } else { 0 };
    // Truncation is the format: the low and high halves are separate fields.
    let (low, high) = (tag.target as u32, (tag.target >> 32) as u32);
    if sb.checksum() == ChecksumKind::V3 {
        let record = TagV3 {
            blocknr: low,
            flags,
            blocknr_high: high,
            checksum: tag.checksum,
        };
        block[at..at + TagV3::LEN].copy_from_slice(&record.bytes());
    } else {
        let checksum_flags = (tag.checksum & 0xFFFF) << 16 | flags;
        if sb.is_64bit() {
            let record = TagCompact64 {
                blocknr: low,
                checksum_flags,
                blocknr_high: high,
            };
            block[at..at + TagCompact64::LEN].copy_from_slice(&record.bytes());
        } else {
            let record = TagCompact {
                blocknr: low,
                checksum_flags,
            };
            block[at..at + TagCompact::LEN].copy_from_slice(&record.bytes());
        }
    }
}

/// A revoke block whose `r_count` does not fit it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct BadCount(pub(crate) u32);

/// The block numbers a revoke block revokes.
pub(crate) fn revokes(block: &[u8], sb: &Superblock) -> Result<Vec<u64>, BadCount> {
    let count = RevokeHeader::read(block)
        .expect("a revoke block holds its header")
        .count;
    let end = block.len() - tail_len(sb);
    let used = usize::try_from(count).map_err(|_| BadCount(count))?;
    if !(REVOKE_RECORDS_AT..=end).contains(&used) {
        return Err(BadCount(count));
    }
    let records = &block[REVOKE_RECORDS_AT..used];
    if sb.is_64bit() {
        Ok(records
            .chunks_exact(RevokeRecord64::LEN)
            .map(|record| {
                RevokeRecord64::read(record)
                    .expect("an 8-byte revoke record")
                    .block
            })
            .collect())
    } else {
        Ok(records
            .chunks_exact(RevokeRecord32::LEN)
            .map(|record| {
                u64::from(
                    RevokeRecord32::read(record)
                        .expect("a 4-byte revoke record")
                        .block,
                )
            })
            .collect())
    }
}

/// The checksum a tag carries for `data` in transaction `sequence`, at the tag's width.
pub(crate) fn data_checksum(sb: &Superblock, sequence: u32, data: &[u8]) -> u32 {
    let crc = crc32c(&[sb.uuid(), &u32_bytes(sequence), data]);
    if sb.checksum() == ChecksumKind::V3 {
        crc
    } else {
        crc & 0xFFFF
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::superblock::tests::raw;

    fn sb(incompat: u32) -> Superblock {
        Superblock::parse(&raw(incompat, 0)).expect("valid")
    }

    #[test]
    fn block_header_and_commit_records_have_literal_big_endian_bytes() {
        let header = BlockHeader {
            magic: MAGIC,
            block_type: COMMIT,
            sequence: 0x0102_0304,
        };
        assert_eq!(
            header.bytes(),
            [0xc0, 0x3b, 0x39, 0x98, 0, 0, 0, 2, 1, 2, 3, 4]
        );
        assert_eq!(BlockHeader::read(&header.bytes()), Some(header));

        let commit = CommitBlock {
            magic: MAGIC,
            block_type: COMMIT,
            sequence: 7,
            checksum_type: 0,
            checksum_size: 0,
            padding: [0, 0],
            checksum: [0x1122_3344, 0x5566_7788, 0, 0, 0, 0, 0, 0],
            commit_sec: 0x0102_0304_0506_0708,
            commit_nsec: 0x090A_0B0C,
            reserved: [0; 4],
        };
        let bytes = commit.bytes();
        assert_eq!(
            &bytes[0x00..0x0C],
            &[0xc0, 0x3b, 0x39, 0x98, 0, 0, 0, 2, 0, 0, 0, 7]
        );
        assert_eq!(&bytes[0x0C..0x10], &[0, 0, 0, 0]);
        assert_eq!(
            &bytes[0x10..0x18],
            &[0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88]
        );
        assert_eq!(&bytes[0x18..0x30], &[0; 0x18]);
        assert_eq!(&bytes[0x30..0x38], &[1, 2, 3, 4, 5, 6, 7, 8]);
        assert_eq!(&bytes[0x38..0x3C], &[9, 10, 11, 12]);
        assert_eq!(&bytes[0x3C..0x40], &[0; 4]);
        assert_eq!(CommitBlock::read(&bytes), Some(commit));
    }

    #[test]
    fn tag_and_revoke_records_have_literal_big_endian_bytes() {
        assert_eq!(
            TagCompact {
                blocknr: 0x0102_0304,
                checksum_flags: 0xA0B0_C0D0,
            }
            .bytes(),
            [1, 2, 3, 4, 0xA0, 0xB0, 0xC0, 0xD0]
        );
        assert_eq!(
            TagCompact64 {
                blocknr: 0x0102_0304,
                checksum_flags: 0xA0B0_C0D0,
                blocknr_high: 0x1122_3344,
            }
            .bytes(),
            [1, 2, 3, 4, 0xA0, 0xB0, 0xC0, 0xD0, 0x11, 0x22, 0x33, 0x44]
        );
        assert_eq!(
            RevokeHeader {
                magic: MAGIC,
                block_type: REVOKE,
                sequence: 7,
                count: 32,
            }
            .bytes(),
            [0xc0, 0x3b, 0x39, 0x98, 0, 0, 0, 5, 0, 0, 0, 7, 0, 0, 0, 32]
        );
        assert_eq!(RevokeRecord32 { block: 0x0102_0304 }.bytes(), [1, 2, 3, 4]);
        assert_eq!(
            RevokeRecord64 {
                block: 0x0102_0304_0506_0708,
            }
            .bytes(),
            [1, 2, 3, 4, 5, 6, 7, 8]
        );
    }

    #[test]
    fn version_3_tags_are_16_bytes_with_a_uuid_after_the_first() {
        let sb = sb(0x10 | 0x2);
        let mut block = [0u8; 1024];
        // Tag 1: block 0x1_0000_0005, escaped, then its UUID.
        let first = TagV3 {
            blocknr: 5,
            flags: FLAG_ESCAPE,
            blocknr_high: 1,
            checksum: 0xDEAD_BEEF,
        };
        block[12..12 + TagV3::LEN].copy_from_slice(&first.bytes());
        // Tag 2 after the UUID: block 9, same UUID, last.
        let second = TagV3 {
            blocknr: 9,
            flags: FLAG_SAME_UUID | FLAG_LAST_TAG,
            blocknr_high: 0,
            checksum: 0,
        };
        block[44..44 + TagV3::LEN].copy_from_slice(&second.bytes());
        let tags = tags(&block, &sb);
        assert_eq!(tags.len(), 2);
        assert_eq!(
            tags[0],
            Tag {
                target: 0x1_0000_0005,
                escaped: true,
                checksum: 0xDEAD_BEEF
            }
        );
        assert_eq!((tags[1].target, tags[1].escaped), (9, false));
    }

    #[test]
    fn version_2_tags_from_e2fsprogs() {
        // Bytes 12..64 of a descriptor debugfs wrote for blocks 0x5dc-0x5de on a 64bit volume
        // with version 2 checksums: 14-byte tags, the UUID (zero here) after the first.
        let mut block = [0u8; 1024];
        let prefix: [u8; 52] = [
            0x00, 0x00, 0x05, 0xdc, 0xb6, 0x19, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x00, 0x00, 0x00, 0x05, 0xdd, 0xb6, 0x19, 0x00, 0x02, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x00, 0x00, 0x00, 0x05, 0xde, 0x4c, 0x61, 0x00, 0x0a,
        ];
        block[12..12 + prefix.len()].copy_from_slice(&prefix);
        let targets: Vec<(u64, u32)> = tags(&block, &sb(0x8 | 0x2))
            .iter()
            .map(|tag| (tag.target, tag.checksum))
            .collect();
        assert_eq!(targets, [(0x5dc, 0xb619), (0x5dd, 0xb619), (0x5de, 0x4c61)]);
    }

    #[test]
    fn version_2_tags_pack_the_checksum_with_the_flags() {
        let sb = sb(0x8);
        let mut block = [0u8; 1024];
        let record = TagCompact {
            blocknr: 77,
            checksum_flags: 0xBEEF_0000 | FLAG_SAME_UUID | FLAG_LAST_TAG,
        };
        block[12..12 + TagCompact::LEN].copy_from_slice(&record.bytes());
        let tags = tags(&block, &sb);
        assert_eq!(
            tags,
            [Tag {
                target: 77,
                escaped: false,
                checksum: 0xBEEF
            }]
        );
    }

    #[test]
    fn tags_stop_before_the_tail() {
        let sb = sb(0x10);
        // No LAST_TAG: every tag has SAME_UUID, so (1024 - 12 - 4) / 16 = 63 fit, and the
        // bytes after them (the tail) are not read as a 64th.
        let mut block = [0u8; 1024];
        let record = TagV3 {
            blocknr: 0,
            flags: FLAG_SAME_UUID,
            blocknr_high: 0,
            checksum: 0,
        };
        for i in 0..63 {
            let at = 12 + i * TagV3::LEN;
            block[at..at + TagV3::LEN].copy_from_slice(&record.bytes());
        }
        block[1020..].fill(0xFF);
        assert_eq!(tags(&block[..], &sb).len(), 63);
    }

    #[test]
    fn tags_read_back_as_they_were_put() {
        for incompat in [0, 0x2, 0x8, 0x8 | 0x2, 0x10, 0x10 | 0x2] {
            let sb = sb(incompat);
            let wide = sb.is_64bit();
            let first = Tag {
                target: if wide { 0x7_0000_0001 } else { 0x7001 },
                escaped: true,
                checksum: if sb.checksum() == ChecksumKind::V3 {
                    0xDEAD_BEEF
                } else {
                    0xBEEF
                },
            };
            let second = Tag {
                target: 42,
                escaped: false,
                checksum: 0,
            };
            let mut block = [0u8; 1024];
            put_tag(&mut block, TAGS_AT, &sb, &first, 0);
            let next = TAGS_AT + tag_size(&sb) + UUID_LEN;
            put_tag(
                &mut block,
                next,
                &sb,
                &second,
                FLAG_SAME_UUID | FLAG_LAST_TAG,
            );
            assert_eq!(tags(&block, &sb), [first, second], "{incompat:#x}");
        }
    }

    #[test]
    fn revoke_records_follow_the_count() {
        let wide = sb(0x2 | 0x1);
        let mut block = [0u8; 1024];
        let header = RevokeHeader {
            magic: 0,
            block_type: 0,
            sequence: 0,
            count: 16 + 16,
        };
        block[..RevokeHeader::LEN].copy_from_slice(&header.bytes());
        block[16..24].copy_from_slice(
            &RevokeRecord64 {
                block: 0x1_0000_0002,
            }
            .bytes(),
        );
        block[24..32].copy_from_slice(&RevokeRecord64 { block: 3 }.bytes());
        assert_eq!(revokes(&block, &wide), Ok(alloc::vec![0x1_0000_0002, 3]));
        let narrow = sb(0x1);
        assert_eq!(revokes(&block, &narrow), Ok(alloc::vec![1, 2, 0, 3]));
        let mut header = RevokeHeader::read(&block).expect("the header");
        header.count = 2000;
        block[..RevokeHeader::LEN].copy_from_slice(&header.bytes());
        assert_eq!(revokes(&block, &narrow), Err(BadCount(2000)));
    }

    #[test]
    fn tails_and_commits_are_checked_with_version_2_and_3_only() {
        let sb3 = sb(0x10);
        let mut block = [0u8; 1024];
        assert!(!tail_ok(&block, &sb3));
        let crc = crc32c_without(&[sb3.uuid()], &block, 1020);
        crate::wire::write_u32(&mut block[1020..], crc);
        assert!(tail_ok(&block, &sb3));
        let crc = crc32c_without(&[sb3.uuid()], &block, COMMIT_CHECKSUM_AT);
        crate::wire::write_u32(&mut block[COMMIT_CHECKSUM_AT..], crc);
        assert!(commit_ok(&block, &sb3));
        let none = sb(0);
        assert!(tail_ok(&[0; 1024], &none) && commit_ok(&[0; 1024], &none));
    }
}
