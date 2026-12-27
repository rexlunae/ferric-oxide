//! The journal superblock, journal block 0.
//!
//! From "Journal Superblock" in "Ext4 Disk Layout". Every field is big-endian:
//!
//! | Offset | Size | Field |
//! | --- | --- | --- |
//! | 0x0 | 12 | block header: `h_magic`, `h_blocktype` (3: version 1, 4: version 2), `h_sequence` |
//! | 0xC | 4 | `s_blocksize` |
//! | 0x10 | 4 | `s_maxlen`: journal length in blocks |
//! | 0x14 | 4 | `s_first`: the first block of the log |
//! | 0x18 | 4 | `s_sequence`: the first transaction expected in the log |
//! | 0x1C | 4 | `s_start`: the block the log starts at; 0 means the journal is clean |
//! | 0x20 | 4 | `s_errno`: nonzero when the journal was aborted on an error |
//! | 0x24 | 4 | `s_feature_compat` (version 2) |
//! | 0x28 | 4 | `s_feature_incompat` (version 2) |
//! | 0x2C | 4 | `s_feature_ro_compat` (version 2) |
//! | 0x30 | 16 | `s_uuid` |
//! | 0x50 | 1 | `s_checksum_type`: 4 is CRC32C |
//! | 0xFC | 4 | `s_checksum`: CRC32C of the 1024-byte superblock with this field zero |
//!
//! The layout is the big-endian `SuperblockRecord` simple_endian record.

use simple_endian::BigEndian;
use thiserror::Error;

use crate::MAGIC;
use crate::checksum::crc32c_without;
use crate::wire::record;

/// The journal superblock's size in bytes; the rest of journal block 0 is unused.
pub const SIZE: usize = 1024;

const BLOCK_TYPE_V1: u32 = 3;
const BLOCK_TYPE_V2: u32 = 4;

/// `COMPAT_CHECKSUM`: version 1 commit-block checksums.
const COMPAT_CHECKSUM: u32 = 0x1;
/// `INCOMPAT_REVOKE`: the log has revoke blocks.
const INCOMPAT_REVOKE: u32 = 0x1;
/// `INCOMPAT_64BIT`: block numbers in tags and revoke records are 64 bits.
const INCOMPAT_64BIT: u32 = 0x2;
/// `INCOMPAT_ASYNC_COMMIT`: commit blocks may be written before the blocks they commit.
const INCOMPAT_ASYNC_COMMIT: u32 = 0x4;
/// `INCOMPAT_CSUM_V2`: version 2 checksums (16-bit tag checksums).
const INCOMPAT_CSUM_V2: u32 = 0x8;
/// `INCOMPAT_CSUM_V3`: version 3 checksums (32-bit tag checksums, 16-byte tags).
const INCOMPAT_CSUM_V3: u32 = 0x10;
/// The incompatible features this crate understands. `INCOMPAT_FAST_COMMIT` (0x20) is not
/// among them.
const INCOMPAT_KNOWN: u32 =
    INCOMPAT_REVOKE | INCOMPAT_64BIT | INCOMPAT_ASYNC_COMMIT | INCOMPAT_CSUM_V2 | INCOMPAT_CSUM_V3;
/// `s_checksum_type` for CRC32C.
const CHECKSUM_TYPE_CRC32C: u8 = 4;
/// Where `s_checksum` is.
const CHECKSUM_AT: usize = 0xFC;

record!(
    /// The fixed 1024-byte journal superblock at journal block 0.
    SuperblockRecord,
    SuperblockRecordWire,
    SIZE,
    [],
    {
        magic: u32 = BigEndian<u32>,
        block_type: u32 = BigEndian<u32>,
        header_sequence: u32 = BigEndian<u32>,
        block_size: u32 = BigEndian<u32>,
        max_len: u32 = BigEndian<u32>,
        first: u32 = BigEndian<u32>,
        sequence: u32 = BigEndian<u32>,
        start: u32 = BigEndian<u32>,
        errno: u32 = BigEndian<u32>,
        compat: u32 = BigEndian<u32>,
        incompat: u32 = BigEndian<u32>,
        ro_compat: u32 = BigEndian<u32>,
        uuid: [u8; 16] = [u8; 16],
        reserved_0: [u8; 16] = [u8; 16],
        checksum_type: u8 = u8,
        reserved_1: [u8; 171] = [u8; 171],
        checksum: u32 = BigEndian<u32>,
        reserved_2: [u8; 768] = [u8; 768],
    }
);

const _: () = {
    assert!(SuperblockRecord::LEN == SIZE);
    assert!(core::mem::offset_of!(SuperblockRecordWire, magic) == 0x00);
    assert!(core::mem::offset_of!(SuperblockRecordWire, block_type) == 0x04);
    assert!(core::mem::offset_of!(SuperblockRecordWire, header_sequence) == 0x08);
    assert!(core::mem::offset_of!(SuperblockRecordWire, block_size) == 0x0C);
    assert!(core::mem::offset_of!(SuperblockRecordWire, max_len) == 0x10);
    assert!(core::mem::offset_of!(SuperblockRecordWire, first) == 0x14);
    assert!(core::mem::offset_of!(SuperblockRecordWire, sequence) == 0x18);
    assert!(core::mem::offset_of!(SuperblockRecordWire, start) == 0x1C);
    assert!(core::mem::offset_of!(SuperblockRecordWire, errno) == 0x20);
    assert!(core::mem::offset_of!(SuperblockRecordWire, compat) == 0x24);
    assert!(core::mem::offset_of!(SuperblockRecordWire, incompat) == 0x28);
    assert!(core::mem::offset_of!(SuperblockRecordWire, ro_compat) == 0x2C);
    assert!(core::mem::offset_of!(SuperblockRecordWire, uuid) == 0x30);
    assert!(core::mem::offset_of!(SuperblockRecordWire, reserved_0) == 0x40);
    assert!(core::mem::offset_of!(SuperblockRecordWire, checksum_type) == 0x50);
    assert!(core::mem::offset_of!(SuperblockRecordWire, reserved_1) == 0x51);
    assert!(core::mem::offset_of!(SuperblockRecordWire, checksum) == CHECKSUM_AT);
    assert!(core::mem::offset_of!(SuperblockRecordWire, reserved_2) == 0x100);
};

/// Which checksums the journal carries.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum ChecksumKind {
    /// None.
    None,
    /// Version 1 (`COMPAT_CHECKSUM`): a checksum in each commit block over the transaction,
    /// which this crate does not verify.
    V1,
    /// Version 2: CRC32C of the superblock, descriptor, revoke and commit blocks, and the low
    /// 16 bits of a CRC32C of each data block in its tag.
    V2,
    /// Version 3: as version 2, with full 32-bit tag checksums.
    V3,
}

impl ChecksumKind {
    /// Whether blocks end in (or carry) CRC32C checksums: version 2 or 3.
    pub const fn is_crc32c(self) -> bool {
        matches!(self, Self::V2 | Self::V3)
    }
}

/// Why a journal superblock was refused.
#[derive(Clone, Debug, Error, PartialEq, Eq)]
#[non_exhaustive]
pub enum SuperblockError {
    /// Fewer than the superblock's 1024 bytes were given.
    #[error("a journal superblock is {SIZE} bytes, got {len}")]
    TooShort {
        /// The number of bytes given.
        len: usize,
    },
    /// `h_magic` is wrong: this is not a JBD2 journal.
    #[error("not a JBD2 journal (magic {found:#010x})")]
    BadMagic {
        /// The value found.
        found: u32,
    },
    /// The block is a journal block, but not a superblock.
    #[error("journal block 0 has block type {found}, not a superblock")]
    NotASuperblock {
        /// The `h_blocktype` found.
        found: u32,
    },
    /// `s_blocksize` is not a power of two from 1 KiB to 64 KiB.
    #[error("unsupported journal block size {size}")]
    BadBlockSize {
        /// The value found.
        size: u32,
    },
    /// `s_first`, `s_maxlen` or `s_start` do not describe a log inside the journal.
    #[error("bad journal geometry (first {first}, length {max_len}, start {start})")]
    BadGeometry {
        /// `s_first`.
        first: u32,
        /// `s_maxlen`.
        max_len: u32,
        /// `s_start`.
        start: u32,
    },
    /// The journal uses incompatible features this crate does not implement.
    #[error("unsupported journal features {bits:#x}")]
    UnsupportedFeatures {
        /// The `s_feature_incompat` bits not understood.
        bits: u32,
    },
    /// Version 2 or 3 checksums with an algorithm other than CRC32C.
    #[error("unsupported journal checksum type {found}")]
    UnsupportedChecksumType {
        /// The `s_checksum_type` found.
        found: u8,
    },
    /// `s_checksum` does not match the superblock.
    #[error("journal superblock checksum {stored:#010x}, expected {computed:#010x}")]
    Checksum {
        /// The value stored.
        stored: u32,
        /// The value computed.
        computed: u32,
    },
}

/// A parsed journal superblock.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Superblock {
    block_size: u32,
    max_len: u32,
    first: u32,
    sequence: u32,
    start: u32,
    errno: i32,
    incompat: u32,
    checksum: ChecksumKind,
    uuid: [u8; 16],
}

impl Superblock {
    /// Parses and checks the superblock in the first 1024 bytes of `raw`.
    ///
    /// # Errors
    ///
    /// A [`SuperblockError`] naming the first check that failed: length, magic, block type,
    /// block size, geometry, features, checksum type and (for version 2 and 3 checksums) the
    /// superblock checksum, in that order.
    pub fn parse(raw: &[u8]) -> Result<Self, SuperblockError> {
        let raw = raw
            .get(..SIZE)
            .ok_or(SuperblockError::TooShort { len: raw.len() })?;
        let record = SuperblockRecord::read(raw).expect("a SIZE-byte slice holds the superblock");
        let magic = record.magic;
        if magic != MAGIC {
            return Err(SuperblockError::BadMagic { found: magic });
        }
        let v2 = match record.block_type {
            BLOCK_TYPE_V1 => false,
            BLOCK_TYPE_V2 => true,
            found => return Err(SuperblockError::NotASuperblock { found }),
        };
        let block_size = record.block_size;
        if !block_size.is_power_of_two() || !(1024..=65536).contains(&block_size) {
            return Err(SuperblockError::BadBlockSize { size: block_size });
        }
        let (max_len, first, start) = (record.max_len, record.first, record.start);
        if first == 0 || first >= max_len || (start != 0 && !(first..max_len).contains(&start)) {
            return Err(SuperblockError::BadGeometry {
                first,
                max_len,
                start,
            });
        }
        // Version 1 superblocks end before the feature fields.
        let (compat, incompat) = if v2 {
            (record.compat, record.incompat)
        } else {
            (0, 0)
        };
        if incompat & !INCOMPAT_KNOWN != 0 {
            return Err(SuperblockError::UnsupportedFeatures {
                bits: incompat & !INCOMPAT_KNOWN,
            });
        }
        let checksum = checksum_kind(compat, incompat);
        if checksum.is_crc32c() {
            check_crc(raw, &record)?;
        }
        Ok(Self {
            block_size,
            max_len,
            first,
            sequence: record.sequence,
            start,
            errno: record.errno as i32,
            incompat,
            checksum,
            uuid: record.uuid,
        })
    }

    /// The journal block size in bytes.
    pub const fn block_size(&self) -> u32 {
        self.block_size
    }

    /// The journal's length in blocks (`s_maxlen`); the log ends before this block.
    pub const fn max_len(&self) -> u32 {
        self.max_len
    }

    /// The first block of the log (`s_first`).
    pub const fn first(&self) -> u32 {
        self.first
    }

    /// The sequence number of the first transaction in the log (`s_sequence`).
    pub const fn sequence(&self) -> u32 {
        self.sequence
    }

    /// The block the log starts at (`s_start`), or 0 when the journal is clean.
    pub const fn start(&self) -> u32 {
        self.start
    }

    /// Whether the log holds transactions that may need replaying.
    pub const fn needs_recovery(&self) -> bool {
        self.start != 0
    }

    /// `s_errno`: nonzero when the journal was aborted after an error, so the file system
    /// should be checked.
    pub const fn errno(&self) -> i32 {
        self.errno
    }

    /// The journal's checksum version.
    pub const fn checksum(&self) -> ChecksumKind {
        self.checksum
    }

    /// The journal UUID (`s_uuid`), which seeds every version 2 and 3 checksum.
    pub const fn uuid(&self) -> &[u8; 16] {
        &self.uuid
    }

    /// Whether the log has revoke blocks.
    pub const fn has_revoke(&self) -> bool {
        self.incompat & INCOMPAT_REVOKE != 0
    }

    /// Whether commit blocks may reach the disk before the blocks they commit
    /// (`INCOMPAT_ASYNC_COMMIT`), so a valid commit does not prove its data is whole.
    pub const fn is_async_commit(&self) -> bool {
        self.incompat & INCOMPAT_ASYNC_COMMIT != 0
    }

    /// Whether block numbers are 64 bits wide.
    pub const fn is_64bit(&self) -> bool {
        self.incompat & INCOMPAT_64BIT != 0
    }

    /// Empties the log in `raw`, the bytes of journal block 0 that [`Superblock::parse`]
    /// read: sets `s_start` to 0 and `s_sequence` to `next_sequence` (normally
    /// [`crate::Recovery::next_sequence`]), and updates the checksum. Write it back only
    /// after every replayed block is on disk.
    ///
    /// # Errors
    ///
    /// [`SuperblockError::TooShort`] when `raw` is shorter than 1024 bytes.
    pub fn mark_recovered(
        &self,
        raw: &mut [u8],
        next_sequence: u32,
    ) -> Result<(), SuperblockError> {
        self.set_log(raw, next_sequence, 0)
    }

    /// Sets `s_sequence` and `s_start` in `raw`, the bytes of journal block 0, and updates
    /// the checksum: [`Superblock::mark_recovered`], and the writer pointing the superblock
    /// at a transaction it logged.
    pub(crate) fn set_log(
        &self,
        raw: &mut [u8],
        sequence: u32,
        start: u32,
    ) -> Result<(), SuperblockError> {
        let len = raw.len();
        let raw = raw
            .get_mut(..SIZE)
            .ok_or(SuperblockError::TooShort { len })?;
        let mut record =
            SuperblockRecord::read(raw).expect("a SIZE-byte slice holds the superblock");
        record.sequence = sequence;
        record.start = start;
        if self.checksum.is_crc32c() {
            record.checksum = 0;
            raw.copy_from_slice(&record.bytes());
            record.checksum = crc32c_without(&[], raw, CHECKSUM_AT);
        }
        raw.copy_from_slice(&record.bytes());
        Ok(())
    }
}

fn checksum_kind(compat: u32, incompat: u32) -> ChecksumKind {
    if incompat & INCOMPAT_CSUM_V3 != 0 {
        ChecksumKind::V3
    } else if incompat & INCOMPAT_CSUM_V2 != 0 {
        ChecksumKind::V2
    } else if compat & COMPAT_CHECKSUM != 0 {
        ChecksumKind::V1
    } else {
        ChecksumKind::None
    }
}

fn check_crc(raw: &[u8], record: &SuperblockRecord) -> Result<(), SuperblockError> {
    if record.checksum_type != CHECKSUM_TYPE_CRC32C {
        return Err(SuperblockError::UnsupportedChecksumType {
            found: record.checksum_type,
        });
    }
    let stored = record.checksum;
    let computed = crc32c_without(&[], raw, CHECKSUM_AT);
    if stored != computed {
        return Err(SuperblockError::Checksum { stored, computed });
    }
    Ok(())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// The fields of a valid version 2 superblock: 1 KiB blocks, 256 blocks, log from block
    /// 1, sequence 7.
    pub(crate) fn base(incompat: u32, start: u32) -> SuperblockRecord {
        SuperblockRecord {
            magic: MAGIC,
            block_type: BLOCK_TYPE_V2,
            header_sequence: 0,
            block_size: 1024,
            max_len: 256,
            first: 1,
            sequence: 7,
            start,
            errno: 0,
            compat: 0,
            incompat,
            ro_compat: 0,
            uuid: [0xAB; 16],
            reserved_0: [0; 16],
            checksum_type: CHECKSUM_TYPE_CRC32C,
            reserved_1: [0; 171],
            checksum: 0,
            reserved_2: [0; 768],
        }
    }

    /// Encodes `record` with its CRC32C checksum set.
    pub(crate) fn sealed(mut record: SuperblockRecord) -> [u8; SIZE] {
        record.checksum = 0;
        let raw = record.bytes();
        record.checksum = crc32c_without(&[], &raw, CHECKSUM_AT);
        record.bytes()
    }

    /// A valid version 2 superblock: 1 KiB blocks, 256 blocks, log from block 1.
    pub(crate) fn raw(incompat: u32, start: u32) -> [u8; SIZE] {
        sealed(base(incompat, start))
    }

    /// As [`raw`], with `max_len` and `sequence` changed.
    pub(crate) fn raw_with(incompat: u32, start: u32, max_len: u32, sequence: u32) -> [u8; SIZE] {
        let mut record = base(incompat, start);
        record.max_len = max_len;
        record.sequence = sequence;
        sealed(record)
    }

    #[test]
    fn parses_the_fields() {
        let sb = Superblock::parse(&raw(INCOMPAT_REVOKE | INCOMPAT_CSUM_V3, 5)).expect("valid");
        assert_eq!((sb.block_size(), sb.max_len(), sb.first()), (1024, 256, 1));
        assert_eq!((sb.sequence(), sb.start()), (7, 5));
        assert!(sb.needs_recovery() && sb.has_revoke() && !sb.is_64bit());
        assert_eq!(sb.checksum(), ChecksumKind::V3);
        assert_eq!(sb.uuid(), &[0xAB; 16]);
    }

    #[test]
    fn superblock_record_has_the_literal_big_endian_layout() {
        let record = SuperblockRecord {
            magic: MAGIC,
            block_type: BLOCK_TYPE_V2,
            header_sequence: 1,
            block_size: 1024,
            max_len: 256,
            first: 1,
            sequence: 0x0102_0304,
            start: 0x0A0B_0C0D,
            errno: 5,
            compat: 0x1122_3344,
            incompat: 0x5566_7788,
            ro_compat: 0x99AA_BBCC,
            uuid: [
                0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0A, 0x0B, 0x0C, 0x0D, 0x0E,
                0x0F, 0x10,
            ],
            reserved_0: [0xAA; 16],
            checksum_type: CHECKSUM_TYPE_CRC32C,
            reserved_1: [0x5A; 171],
            checksum: 0xDEAD_BEEF,
            reserved_2: [0xC3; 768],
        };
        let bytes = record.bytes();
        assert_eq!(&bytes[0x00..0x08], &[0xC0, 0x3B, 0x39, 0x98, 0, 0, 0, 4]);
        assert_eq!(&bytes[0x08..0x0C], &[0, 0, 0, 1]);
        assert_eq!(&bytes[0x0C..0x10], &[0, 0, 0x04, 0]);
        assert_eq!(&bytes[0x10..0x14], &[0, 0, 1, 0]);
        assert_eq!(&bytes[0x14..0x18], &[0, 0, 0, 1]);
        assert_eq!(&bytes[0x18..0x1C], &[1, 2, 3, 4]);
        assert_eq!(&bytes[0x1C..0x20], &[10, 11, 12, 13]);
        assert_eq!(&bytes[0x20..0x24], &[0, 0, 0, 5]);
        assert_eq!(&bytes[0x24..0x28], &[0x11, 0x22, 0x33, 0x44]);
        assert_eq!(&bytes[0x28..0x2C], &[0x55, 0x66, 0x77, 0x88]);
        assert_eq!(&bytes[0x2C..0x30], &[0x99, 0xAA, 0xBB, 0xCC]);
        assert_eq!(
            &bytes[0x30..0x40],
            &[1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16]
        );
        assert_eq!(&bytes[0x40..0x50], &[0xAA; 16]);
        assert_eq!(bytes[0x50], 4);
        assert_eq!(&bytes[0x51..0xFC], &[0x5A; 171]);
        assert_eq!(&bytes[0xFC..0x100], &[0xDE, 0xAD, 0xBE, 0xEF]);
        assert_eq!(&bytes[0x100..0x400], &[0xC3; 768]);
        assert_eq!(SuperblockRecord::read(&bytes), Some(record));
    }

    #[test]
    fn refuses_what_it_cannot_read() {
        let short = Superblock::parse(&[0; 100]);
        assert_eq!(short, Err(SuperblockError::TooShort { len: 100 }));
        let mut bad = raw(0, 0);
        bad[0] = 0;
        assert!(matches!(
            Superblock::parse(&bad),
            Err(SuperblockError::BadMagic { .. })
        ));
        let fast_commit = raw(0x20, 0);
        assert_eq!(
            Superblock::parse(&fast_commit),
            Err(SuperblockError::UnsupportedFeatures { bits: 0x20 })
        );
        let outside = raw(0, 300);
        assert!(matches!(
            Superblock::parse(&outside),
            Err(SuperblockError::BadGeometry { start: 300, .. })
        ));
    }

    #[test]
    fn checks_the_checksum_only_when_there_is_one() {
        let mut csum = raw(INCOMPAT_CSUM_V2, 0);
        csum[0x200] ^= 1;
        assert!(matches!(
            Superblock::parse(&csum),
            Err(SuperblockError::Checksum { .. })
        ));
        let mut plain = raw(0, 0);
        plain[0x200] ^= 1;
        assert!(Superblock::parse(&plain).is_ok());
        let mut md5 = raw(INCOMPAT_CSUM_V3, 0);
        md5[0x50] = 2;
        assert_eq!(
            Superblock::parse(&md5),
            Err(SuperblockError::UnsupportedChecksumType { found: 2 })
        );
    }

    #[test]
    fn marking_recovered_empties_the_log_and_keeps_the_checksum_valid() {
        let mut block = raw(INCOMPAT_CSUM_V3, 9);
        let sb = Superblock::parse(&block).expect("valid");
        sb.mark_recovered(&mut block, 12).expect("long enough");
        let after = Superblock::parse(&block).expect("still valid");
        assert_eq!((after.start(), after.sequence()), (0, 12));
        assert!(!after.needs_recovery());
    }
}
