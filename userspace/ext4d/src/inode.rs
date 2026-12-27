//! Fields of the on-disk inode that `ext4-view` does not expose, read and (with `write`)
//! written in place: the timestamps and the extra-field size that says which of their
//! high-precision halves an inode has.
//!
//! # Specification
//!
//! Written from "Ext4 Disk Layout" on the ext4 wiki at kernel.org: "Inode Table" (the field
//! offsets and `i_extra_isize`) and "Inode Timestamps" (the epoch bits and nanoseconds in the
//! `_extra` fields). No code here comes from the Linux kernel or from e2fsprogs.

use simple_endian::LittleEndian;

use crate::wire::{read_field, wire_record};

wire_record!(
    /// The original 128-byte inode prefix ("Inode Table", Ext4 Disk Layout), with fields this
    /// crate does not use kept as raw bytes so rewriting one field preserves every other byte.
    pub(crate) struct Inode, InodeWire, 128,
    [#[cfg(any(feature = "write", test))]],
    {
        mode: u16,                    // 0x00
        uid: u16,                     // 0x02
        size_lo: u32,                 // 0x04
        atime: u32,                   // 0x08
        ctime: u32,                   // 0x0C
        mtime: u32,                   // 0x10
        deletion_time: u32,           // 0x14
        gid: u16,                     // 0x18
        links_count: u16,             // 0x1A
        blocks_lo: u32,               // 0x1C
        flags: u32,                   // 0x20
        osd1: u32,                    // 0x24
        block: [u8; 60],              // 0x28
        generation: u32,              // 0x64
        file_acl_lo: u32,             // 0x68
        size_high: u32,               // 0x6C
        obso_faddr: u32,              // 0x70
        blocks_high: u16,             // 0x74
        file_acl_high: u16,           // 0x76
        uid_high: u16,                // 0x78
        gid_high: u16,                // 0x7A
        checksum_lo: u16,             // 0x7C
        reserved: u16,                // 0x7E
    }
);

/// An inode shorter than the 128-byte original prefix.
#[cfg(any(feature = "write", test))]
fn short() -> std::io::Error {
    std::io::Error::new(
        std::io::ErrorKind::UnexpectedEof,
        "an inode prefix is 128 bytes",
    )
}

impl Inode {
    /// Decode the inode's original prefix, leaving its extra fields untouched.
    #[cfg(any(feature = "write", test))]
    pub(crate) fn decode(inode: &[u8]) -> std::io::Result<Self> {
        Self::read(inode).ok_or_else(short)
    }

    /// The size of a regular file, from both halves of `i_size`.
    pub(crate) fn size(&self) -> u64 {
        u64::from(self.size_high) << 32 | u64::from(self.size_lo)
    }

    /// Store both halves of a regular file's size and preserve every other field.
    #[cfg(any(feature = "write", test))]
    pub(crate) fn put_size(mut self, inode: &mut [u8], size: u64) -> std::io::Result<()> {
        self.size_lo = size as u32;
        self.size_high = (size >> 32) as u32;
        self.write_prefix(inode)
    }

    /// Store `flags` in `i_flags` and preserve every other field.
    #[cfg(any(feature = "write", test))]
    pub(crate) fn put_flags(mut self, inode: &mut [u8], flags: u32) -> std::io::Result<()> {
        self.flags = flags;
        self.write_prefix(inode)
    }

    #[cfg(any(feature = "write", test))]
    fn write_prefix(self, inode: &mut [u8]) -> std::io::Result<()> {
        let prefix = inode
            .get_mut(..core::mem::size_of::<InodeWire>())
            .ok_or_else(short)?;
        self.write(prefix).expect("the prefix is the record's size");
        Ok(())
    }
}

/// `i_atime`, `i_ctime`, `i_mtime`: the low 32 bits of the seconds, signed.
pub(crate) const I_ATIME: usize = 0x8;
pub(crate) const I_CTIME: usize = 0xC;
pub(crate) const I_MTIME: usize = 0x10;
/// `i_extra_isize`: how many bytes past the first 128 the fields below take.
pub(crate) const I_EXTRA_ISIZE: usize = 0x80;
/// `i_ctime_extra`, `i_mtime_extra`, `i_atime_extra`: epoch bits and nanoseconds.
pub(crate) const I_CTIME_EXTRA: usize = 0x84;
pub(crate) const I_MTIME_EXTRA: usize = 0x88;
pub(crate) const I_ATIME_EXTRA: usize = 0x8C;
/// The size of the original (revision 0) inode, before the extra fields.
pub(crate) const GOOD_OLD_INODE_SIZE: usize = 128;

/// Whether the inode's extra fields reach past byte `end`.
pub(crate) fn has_extra(inode: &[u8], end: usize) -> bool {
    if inode.len() <= GOOD_OLD_INODE_SIZE {
        return false;
    }
    let extra_isize = read_field::<LittleEndian<u16>>(inode, I_EXTRA_ISIZE)
        .expect("an inode with extra fields is longer than its original prefix");
    GOOD_OLD_INODE_SIZE + usize::from(extra_isize.to_native()) >= end && inode.len() >= end
}

/// The time in the seconds field at `field` and, if the inode has it, the extra field at
/// `extra`, as seconds since the epoch and nanoseconds.
///
/// The seconds field holds the low 32 bits of the seconds, read as signed. The extra field's
/// low two bits (the epoch) add multiples of 2^32 to that, and its upper 30 bits hold the
/// nanoseconds. Without the extra field the time is whole seconds from 1901 to 2038.
pub(crate) fn time(inode: &[u8], field: usize, extra: usize) -> (i64, u32) {
    let seconds = read_field::<LittleEndian<u32>>(inode, field)
        .expect("a timestamp field fits the inode")
        .to_native();
    let low = i64::from(seconds as i32);
    if has_extra(inode, extra + 4) {
        let encoded = read_field::<LittleEndian<u32>>(inode, extra)
            .expect("has_extra checked the extra timestamp field fits the inode")
            .to_native();
        (low + (i64::from(encoded & 3) << 32), encoded >> 2)
    } else {
        (low, 0)
    }
}

/// The inode's access, modification and change times, all read from the same copy of it.
pub(crate) fn times(inode: &[u8]) -> InodeTimes {
    InodeTimes {
        accessed: time(inode, I_ATIME, I_ATIME_EXTRA),
        modified: time(inode, I_MTIME, I_MTIME_EXTRA),
        changed: time(inode, I_CTIME, I_CTIME_EXTRA),
    }
}

use crate::lookup::InodeTimes;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wire::write_field;

    fn change_time(inode: &[u8]) -> (i64, u32) {
        times(inode).changed
    }

    /// A 256-byte inode with `i_extra_isize` `extra_isize`, change time `ctime` and
    /// `i_ctime_extra` `extra`.
    fn inode(extra_isize: u16, ctime: u32, extra: u32) -> Vec<u8> {
        let mut inode = vec![0; 256];
        write_field(&mut inode, I_EXTRA_ISIZE, &LittleEndian::from(extra_isize));
        write_field(&mut inode, I_CTIME, &LittleEndian::from(ctime));
        write_field(&mut inode, I_CTIME_EXTRA, &LittleEndian::from(extra));
        inode
    }

    #[test]
    fn the_extra_field_adds_epochs_and_nanoseconds() {
        // basic.ext4's files: 0x6adbb8f6 with an empty extra field.
        assert_eq!(change_time(&inode(32, 0x6ADB_B8F6, 0)), (0x6ADB_B8F6, 0));
        // 999_999_999 ns in epoch 0; then the epochs past 2038, up to 2446.
        let ns = 999_999_999u32 << 2;
        assert_eq!(change_time(&inode(32, 5, ns)), (5, 999_999_999));
        assert_eq!(change_time(&inode(32, 0x8000_0000, 1)), (1 << 31, 0));
        assert_eq!(
            change_time(&inode(32, 0x7FFF_FFFF, 3)),
            (3 * (1 << 32) + i64::from(i32::MAX), 0)
        );
        // Before 1970.
        assert_eq!(change_time(&inode(32, u32::MAX, 0)), (-1, 0));
    }

    #[test]
    fn without_the_extra_field_times_are_32_bit_seconds() {
        // i_extra_isize too small to reach i_ctime_extra, and a 128-byte inode.
        assert_eq!(
            change_time(&inode(4, 0x8000_0000, 7 << 2)),
            (i64::from(i32::MIN), 0)
        );
        let mut small = inode(32, 9, 7 << 2);
        small.truncate(GOOD_OLD_INODE_SIZE);
        assert_eq!(change_time(&small), (9, 0));
    }

    #[test]
    fn inode_prefix_pins_the_little_endian_layout() {
        let mut bytes = [0u8; 128];
        bytes[0x00..0x02].copy_from_slice(&[0xA4, 0x81]); // i_mode 0x81A4
        bytes[0x02..0x04].copy_from_slice(&[0xE8, 0x03]); // i_uid 1000
        bytes[0x04..0x08].copy_from_slice(&[0x89, 0x67, 0x45, 0x23]); // i_size_lo 0x23456789
        bytes[0x08..0x0C].copy_from_slice(&[0x01, 0x02, 0x03, 0x04]); // i_atime
        bytes[0x0C..0x10].copy_from_slice(&[0x11, 0x12, 0x13, 0x14]); // i_ctime
        bytes[0x10..0x14].copy_from_slice(&[0x21, 0x22, 0x23, 0x24]); // i_mtime
        bytes[0x14..0x18].copy_from_slice(&[0x31, 0x32, 0x33, 0x34]); // i_dtime
        bytes[0x18..0x1A].copy_from_slice(&[0x64, 0x00]); // i_gid 100
        bytes[0x1A..0x1C].copy_from_slice(&[0x02, 0x00]); // i_links_count 2
        bytes[0x1C..0x20].copy_from_slice(&[0x00, 0x08, 0x00, 0x00]); // i_blocks_lo 2048
        bytes[0x20..0x24].copy_from_slice(&[0x00, 0x00, 0x08, 0x00]); // i_flags 0x80000
        bytes[0x24..0x28].copy_from_slice(&[0xAA, 0xBB, 0xCC, 0xDD]); // i_osd1
        for (i, byte) in bytes[0x28..0x64].iter_mut().enumerate() {
            *byte = i as u8; // i_block
        }
        bytes[0x64..0x68].copy_from_slice(&[0x78, 0x56, 0x34, 0x12]); // i_generation
        bytes[0x68..0x6C].copy_from_slice(&[0x01, 0x00, 0x00, 0x00]); // i_file_acl_lo
        bytes[0x6C..0x70].copy_from_slice(&[0x02, 0x00, 0x00, 0x00]); // i_size_high 2
        bytes[0x70..0x74].copy_from_slice(&[0x03, 0x00, 0x00, 0x00]); // i_obso_faddr
        bytes[0x74..0x76].copy_from_slice(&[0x04, 0x00]); // l_i_blocks_high 4
        bytes[0x76..0x78].copy_from_slice(&[0x05, 0x00]); // l_i_file_acl_high 5
        bytes[0x78..0x7A].copy_from_slice(&[0x06, 0x00]); // l_i_uid_high 6
        bytes[0x7A..0x7C].copy_from_slice(&[0x07, 0x00]); // l_i_gid_high 7
        bytes[0x7C..0x7E].copy_from_slice(&[0x08, 0x00]); // l_i_checksum_lo 8
        bytes[0x7E..0x80].copy_from_slice(&[0x09, 0x00]); // l_i_reserved 9

        let record = Inode::read(&bytes).expect("a 128-byte inode");
        assert_eq!(record.mode, 0x81A4);
        assert_eq!(record.uid, 1000);
        assert_eq!(record.size_lo, 0x2345_6789);
        assert_eq!(record.size(), (2 << 32) | 0x2345_6789);
        assert_eq!(record.atime, 0x0403_0201);
        assert_eq!(record.ctime, 0x1413_1211);
        assert_eq!(record.mtime, 0x2423_2221);
        assert_eq!(record.deletion_time, 0x3433_3231);
        assert_eq!(record.gid, 100);
        assert_eq!(record.links_count, 2);
        assert_eq!(record.blocks_lo, 2048);
        assert_eq!(record.flags, 0x8_0000);
        assert_eq!(record.osd1, 0xDDCC_BBAA);
        assert_eq!(&record.block[..4], &[0, 1, 2, 3]);
        assert_eq!(record.block[59], 59);
        assert_eq!(record.generation, 0x1234_5678);
        assert_eq!(record.file_acl_lo, 1);
        assert_eq!(record.size_high, 2);
        assert_eq!(record.obso_faddr, 3);
        assert_eq!(record.blocks_high, 4);
        assert_eq!(record.file_acl_high, 5);
        assert_eq!(record.uid_high, 6);
        assert_eq!(record.gid_high, 7);
        assert_eq!(record.checksum_lo, 8);
        assert_eq!(record.reserved, 9);

        let mut back = [0u8; 128];
        record.write(&mut back).expect("a 128-byte inode");
        assert_eq!(back, bytes);
        assert_eq!(size_of::<InodeWire>(), 128);
    }

    #[test]
    fn size_and_flags_preserve_the_fixture_encoding() {
        let image = include_bytes!("../tests/fixtures/basic.ext4").to_vec();
        let window = crate::device::Window::whole(image).unwrap();
        let number = crate::lookup::inode_of(&window, "/hello.txt").unwrap();
        let sb = crate::journal::read_volume_superblock(&window).unwrap();
        let volume = crate::journal::map::Volume::parse(&sb).unwrap();
        let mut inode = volume.read_inode(&window, number).unwrap();
        let original = inode.clone();
        let native = Inode::decode(&inode).unwrap();
        let size = native.size();
        native.put_size(&mut inode, size).unwrap();
        assert_eq!(inode, original);
        // Literal format bytes test both halves independently of the encoder.
        inode[4..8].copy_from_slice(&[0x89, 0x67, 0x45, 0x23]);
        inode[0x6C..0x70].copy_from_slice(&[1, 0, 0, 0]);
        inode[0x20..0x24].copy_from_slice(&[0, 0, 8, 0]);
        let native = Inode::decode(&inode).unwrap();
        assert_eq!(native.size(), 0x1_2345_6789);
        assert_eq!(native.flags, 0x8_0000);
        let mut expected = inode.clone();
        expected[4..8].copy_from_slice(&[4, 3, 2, 1]);
        expected[0x6C..0x70].copy_from_slice(&[2, 0, 0, 0]);
        native.put_size(&mut inode, 0x2_0102_0304).unwrap();
        assert_eq!(inode, expected);
        let mut flagged = inode.clone();
        flagged[0x20..0x24].copy_from_slice(&[0, 0, 8, 0]);
        Inode::decode(&inode)
            .unwrap()
            .put_flags(&mut inode, 0x8_0000)
            .unwrap();
        assert_eq!(inode, flagged);
    }
}
