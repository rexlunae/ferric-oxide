//! Literal-byte fixtures for the journal superblock and the writer's metadata blocks.

mod support;

use std::convert::Infallible;

use ferric_jbd2::{
    ChecksumKind, CommitTime, JournalRead, JournalWrite, Recovery, Superblock, Writer,
};
use simple_endian::BigEndian;
use support::encode;

const BLOCK: usize = 1024;
const BLOCKS: usize = 64;

/// The first 256 bytes of a version 2 journal superblock with version 3 checksums and
/// 64-bit tags: 1 KiB blocks, 64 blocks, log from block 1, sequence 7, start 5, UUID
/// `0xAB..`, checksum type 4 and the CRC32C checksum at 0xFC. Bytes 0x100..0x400 are zero.
const SUPERBLOCK: [u8; 256] = [
    // 0x00
    0xc0, 0x3b, 0x39, 0x98, 0x00, 0x00, 0x00, 0x04, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x04, 0x00,
    // 0x10
    0x00, 0x00, 0x00, 0x40, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x07, 0x00, 0x00, 0x00, 0x05,
    // 0x20
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x13, 0x00, 0x00, 0x00, 0x00,
    // 0x30
    0xab, 0xab, 0xab, 0xab, 0xab, 0xab, 0xab, 0xab, 0xab, 0xab, 0xab, 0xab, 0xab, 0xab, 0xab, 0xab,
    // 0x40
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, // 0x50
    0x04, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, // 0x60
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, // 0x70
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, // 0x80
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, // 0x90
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, // 0xA0
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, // 0xB0
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, // 0xC0
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, // 0xD0
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, // 0xE0
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, // 0xF0
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x42, 0x3f, 0x72, 0xea,
];

fn superblock() -> [u8; BLOCK] {
    let mut raw = [0; BLOCK];
    raw[..SUPERBLOCK.len()].copy_from_slice(&SUPERBLOCK);
    raw
}

#[test]
fn superblock_decodes_literal_bytes() {
    let sb = Superblock::parse(&superblock()).expect("the literal fixture is valid");
    assert_eq!((sb.block_size(), sb.max_len(), sb.first()), (1024, 64, 1));
    assert_eq!((sb.sequence(), sb.start(), sb.errno()), (7, 5, 0));
    assert_eq!(sb.checksum(), ChecksumKind::V3);
    assert_eq!(sb.uuid(), &[0xAB; 16]);
    assert!(sb.needs_recovery() && sb.has_revoke() && sb.is_64bit());
    assert!(!sb.is_async_commit());
}

#[test]
fn marking_recovered_writes_literal_sequence_and_start() {
    let mut raw = superblock();
    let sb = Superblock::parse(&raw).expect("valid");
    sb.mark_recovered(&mut raw, 8).expect("a full block");
    assert_eq!(&raw[0x18..0x20], &[0, 0, 0, 8, 0, 0, 0, 0]);
    let after = Superblock::parse(&raw).expect("still valid");
    assert_eq!((after.sequence(), after.start()), (8, 0));
    assert_ne!(&raw[0xFC..0x100], &SUPERBLOCK[0xFC..0x100]);
}

struct Memory {
    journal: Vec<u8>,
    home: Vec<u8>,
}

impl JournalRead for Memory {
    type Error = Infallible;

    fn read_block(&self, block: u32, buf: &mut [u8]) -> Result<(), Infallible> {
        let at = block as usize * BLOCK;
        buf.copy_from_slice(&self.journal[at..at + BLOCK]);
        Ok(())
    }
}

impl JournalWrite for Memory {
    fn write_block(&mut self, block: u32, buf: &[u8]) -> Result<(), Infallible> {
        let at = block as usize * BLOCK;
        self.journal[at..at + BLOCK].copy_from_slice(buf);
        Ok(())
    }

    fn write_home(&mut self, target: u64, buf: &[u8]) -> Result<(), Infallible> {
        let at = target as usize * BLOCK;
        self.home[at..at + BLOCK].copy_from_slice(buf);
        Ok(())
    }

    fn flush(&mut self) -> Result<(), Infallible> {
        Ok(())
    }
}

#[test]
fn writer_metadata_blocks_have_literal_big_endian_headers_and_commit_time() {
    let mut clean = superblock();
    let sb = Superblock::parse(&clean).expect("valid");
    sb.mark_recovered(&mut clean, 7).expect("a full block");
    let mut memory = Memory {
        journal: vec![0; BLOCKS * BLOCK],
        home: vec![0; BLOCKS * BLOCK],
    };
    memory.journal[..BLOCK].copy_from_slice(&clean);
    let mut writer = Writer::new(&clean).expect("an empty journal");
    let mut transaction = writer.transaction();
    transaction.log(5, &[0x55; BLOCK]).expect("one block");
    let time = CommitTime {
        seconds: 0x0102_0304_0506_0708,
        nanoseconds: 0x090A_0B0C,
    };
    let committed = writer
        .commit(&mut memory, transaction, time)
        .expect("committed");
    assert_eq!(committed.sequence(), 7);

    let descriptor = &memory.journal[BLOCK..2 * BLOCK];
    assert_eq!(
        &descriptor[..12],
        &[0xc0, 0x3b, 0x39, 0x98, 0, 0, 0, 1, 0, 0, 0, 7]
    );
    assert_eq!(&descriptor[12..24], &[0, 0, 0, 5, 0, 0, 0, 8, 0, 0, 0, 0]);
    assert_ne!(&descriptor[24..28], &[0; 4]);
    assert_eq!(&descriptor[28..44], &[0xAB; 16]);

    let commit = &memory.journal[3 * BLOCK..4 * BLOCK];
    assert_eq!(
        &commit[..12],
        &[0xc0, 0x3b, 0x39, 0x98, 0, 0, 0, 2, 0, 0, 0, 7]
    );
    assert_eq!(&commit[0x0C..0x10], &[0, 0, 0, 0]);
    assert_eq!(&commit[0x14..0x30], &[0; 0x1C]);
    assert_eq!(&commit[0x30..0x38], &[1, 2, 3, 4, 5, 6, 7, 8]);
    assert_eq!(&commit[0x38..0x3C], &[9, 10, 11, 12]);
    assert_eq!(&commit[0x3C..0x40], &[0; 4]);
    let mut zeroed = commit.to_vec();
    zeroed[0x10..0x14].fill(0);
    let expected = ferric_jbd2::crc32c(&[&[0xAB; 16], &zeroed]);
    assert_eq!(&commit[0x10..0x14], &encode(BigEndian::from(expected))[..]);

    let sb = Superblock::parse(&memory.journal[..BLOCK]).expect("valid");
    let recovery = Recovery::scan(&memory, &sb).expect("valid log");
    assert_eq!(recovery.writes().len(), 1);
    assert_eq!(recovery.writes()[0].target, 5);
    writer
        .checkpoint(&mut memory, committed)
        .expect("checkpointed");
}
