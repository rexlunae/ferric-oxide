//! On-disk initfs record layout.
//!
//! Each record is defined once as a native struct with `#[derive(Endianize)]` and
//! `#[endian(le)]`. The derive generates the packed `*Wire` companion whose multi-byte
//! fields are `simple_endian::LittleEndian` words; the image is read and written through
//! those wire types at the `plain` byte boundary, and callers work with native integers.

use simple_endian::Endianize;

/// The width of the image magic in bytes.
pub const MAGIC_LEN: usize = 8;
/// The magic that starts every initfs image.
pub const MAGIC: [u8; MAGIC_LEN] = *b"RedoxFtw";

/// The initfs image magic.
pub type Magic = [u8; MAGIC_LEN];

/// A byte offset into the initfs image.
pub type Offset = u32;

/// A byte length in the initfs image.
pub type Length = u32;

/// The initfs image header.
#[derive(Endianize, Clone, Copy, Debug, PartialEq, Eq)]
#[endian(le)]
#[wire_repr(C, packed)]
#[wire_derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(C)]
pub struct Header {
    /// The image magic, [`MAGIC`].
    pub magic: [u8; MAGIC_LEN],
    /// The byte offset of the inode table.
    pub inode_table_offset: Offset,
    /// The total size of the initfs image in bytes.
    pub initfs_size: u64,
    /// The page size the image was built for.
    pub page_size: u16,
    /// The inode number of the root directory.
    pub root_inode: u16,
    /// The number of inodes in the inode table.
    pub inode_count: u16,
    /// The ELF entry point of the bootstrap executable.
    pub bootstrap_entry: u64,
}

/// The fixed header of each inode record.
#[derive(Endianize, Clone, Copy, Debug, PartialEq, Eq)]
#[endian(le)]
#[wire_repr(C, packed)]
#[wire_derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(C)]
pub struct InodeHeader {
    /// The [`InodeType`] discriminant.
    pub type_: u32,
    /// The byte length of the inode's contents.
    pub length: Length,
    /// The byte offset of the inode's contents.
    pub offset: Offset,
}

/// The kind of a directory entry's inode.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum InodeType {
    /// A regular file.
    RegularFile = 0x0,
    /// An executable file.
    ExecutableFile = 0x1,
    /// A directory.
    Dir = 0x2,
    /// A symbolic link.
    Link = 0x3,
    // All other bit patterns are reserved... for now.
}

impl TryFrom<u32> for InodeType {
    type Error = ();

    fn try_from(value: u32) -> Result<Self, ()> {
        Ok(if value == InodeType::RegularFile as u32 {
            InodeType::RegularFile
        } else if value == InodeType::ExecutableFile as u32 {
            InodeType::ExecutableFile
        } else if value == InodeType::Dir as u32 {
            InodeType::Dir
        } else if value == InodeType::Link as u32 {
            InodeType::Link
        } else {
            return Err(());
        })
    }
}

/// A directory entry.
#[derive(Endianize, Clone, Copy, Debug, PartialEq, Eq)]
#[endian(le)]
#[wire_repr(C, packed)]
#[wire_derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(C)]
pub struct DirEntry {
    /// The inode number the entry names.
    pub inode: u16,
    /// The name length in bytes.
    pub name_len: u16,
    /// The byte offset of the name in the image.
    pub name_offset: Offset,
}

const _: () = {
    // Ensure the on-disk offsets and sizes used by the bootloader stay stable.
    assert!(core::mem::size_of::<HeaderWire>() == 34);
    assert!(core::mem::align_of::<HeaderWire>() == 1);
    assert!(core::mem::offset_of!(HeaderWire, bootstrap_entry) == 0x1a);
    assert!(core::mem::size_of::<InodeHeaderWire>() == 12);
    assert!(core::mem::align_of::<InodeHeaderWire>() == 1);
    assert!(core::mem::size_of::<DirEntryWire>() == 8);
    assert!(core::mem::align_of::<DirEntryWire>() == 1);
};

// SAFETY: the generated packed wire record has no padding and contains only byte arrays
// and little-endian integer wrappers, so every bit pattern is valid.
unsafe impl plain::Plain for HeaderWire {}
// SAFETY: the generated packed wire record has no padding and contains only little-endian
// integer wrappers, so every bit pattern is valid.
unsafe impl plain::Plain for InodeHeaderWire {}
// SAFETY: the generated packed wire record has no padding and contains only little-endian
// integer wrappers, so every bit pattern is valid.
unsafe impl plain::Plain for DirEntryWire {}

#[cfg(test)]
mod tests {
    use super::*;

    fn encode<T: plain::Plain + Copy>(value: T, bytes: &mut [u8]) {
        assert_eq!(bytes.len(), core::mem::size_of::<T>());
        *plain::from_mut_bytes::<T>(bytes).expect("fixture has record alignment and size") = value;
    }

    fn decode<T: plain::Plain + Copy>(bytes: &[u8]) -> T {
        *plain::from_bytes::<T>(bytes).expect("fixture has record alignment and size")
    }

    struct Sink<'a> {
        bytes: &'a mut [u8],
        at: usize,
    }

    impl Extend<u8> for Sink<'_> {
        fn extend<T: IntoIterator<Item = u8>>(&mut self, iter: T) {
            for byte in iter {
                self.bytes[self.at] = byte;
                self.at += 1;
            }
        }
    }

    #[test]
    fn wire_words_have_literal_little_endian_bytes() {
        use simple_endian::{FromSlice, LittleEndian};

        fn encode<T: FromSlice>(value: T) -> ([u8; 8], usize) {
            let mut bytes = [0_u8; 8];
            let mut sink = Sink {
                bytes: &mut bytes,
                at: 0,
            };
            value
                .write_to_extend(&mut sink)
                .expect("a wire word fits its fixed width");
            let written = sink.at;
            (bytes, written)
        }

        let (bytes, written) = encode(LittleEndian::<u16>::from(0x1234_u16));
        assert_eq!(&bytes[..written], &[0x34, 0x12]);

        let (bytes, written) = encode(LittleEndian::<u32>::from(0x1122_3344_u32));
        assert_eq!(&bytes[..written], &[0x44, 0x33, 0x22, 0x11]);

        let (bytes, written) = encode(LittleEndian::<u64>::from(0x0102_0304_0506_0708_u64));
        assert_eq!(
            &bytes[..written],
            &[0x08, 0x07, 0x06, 0x05, 0x04, 0x03, 0x02, 0x01]
        );
    }

    const HEADER_FIXTURE: [u8; 34] = [
        0x52, 0x65, 0x64, 0x6f, 0x78, 0x46, 0x74, 0x77, // "RedoxFtw"
        0x44, 0x33, 0x22, 0x11, // inode_table_offset
        0x08, 0x07, 0x06, 0x05, 0x04, 0x03, 0x02, 0x01, // initfs_size
        0x00, 0x10, // page_size
        0x34, 0x12, // root_inode
        0xab, 0x00, // inode_count
        0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88, // bootstrap_entry
    ];

    #[test]
    fn header_has_literal_little_endian_bytes() {
        let header = Header {
            magic: MAGIC,
            inode_table_offset: 0x1122_3344,
            initfs_size: 0x0102_0304_0506_0708,
            page_size: 0x1000,
            root_inode: 0x1234,
            inode_count: 0x00ab,
            bootstrap_entry: 0x8877_6655_4433_2211,
        };

        let mut bytes = [0_u8; core::mem::size_of::<HeaderWire>()];
        encode(HeaderWire::from(header), &mut bytes);
        assert_eq!(bytes, HEADER_FIXTURE);

        let decoded = Header::from(decode::<HeaderWire>(&HEADER_FIXTURE));
        assert_eq!(decoded, header);
        assert_eq!(decoded.magic, MAGIC);
        assert_eq!(decoded.inode_table_offset, 0x1122_3344);
        assert_eq!(decoded.initfs_size, 0x0102_0304_0506_0708);
        assert_eq!(decoded.page_size, 0x1000);
        assert_eq!(decoded.root_inode, 0x1234);
        assert_eq!(decoded.inode_count, 0x00ab);
        assert_eq!(decoded.bootstrap_entry, 0x8877_6655_4433_2211);
    }

    const INODE_HEADER_FIXTURE: [u8; 12] = [
        0x04, 0x03, 0x02, 0x01, // type_
        0xdd, 0xcc, 0xbb, 0xaa, // length
        0x44, 0x33, 0x22, 0x11, // offset
    ];

    #[test]
    fn inode_header_has_literal_little_endian_bytes() {
        let inode = InodeHeader {
            type_: 0x0102_0304,
            length: 0xaabb_ccdd,
            offset: 0x1122_3344,
        };

        let mut bytes = [0_u8; core::mem::size_of::<InodeHeaderWire>()];
        encode(InodeHeaderWire::from(inode), &mut bytes);
        assert_eq!(bytes, INODE_HEADER_FIXTURE);

        let decoded = InodeHeader::from(decode::<InodeHeaderWire>(&INODE_HEADER_FIXTURE));
        assert_eq!(decoded, inode);
        assert_eq!(decoded.type_, 0x0102_0304);
        assert_eq!(decoded.length, 0xaabb_ccdd);
        assert_eq!(decoded.offset, 0x1122_3344);
    }

    const DIR_ENTRY_FIXTURE: [u8; 8] = [
        0x34, 0x12, // inode
        0x06, 0x05, // name_len
        0x44, 0x33, 0x22, 0x11, // name_offset
    ];

    #[test]
    fn dir_entry_has_literal_little_endian_bytes() {
        let entry = DirEntry {
            inode: 0x1234,
            name_len: 0x0506,
            name_offset: 0x1122_3344,
        };

        let mut bytes = [0_u8; core::mem::size_of::<DirEntryWire>()];
        encode(DirEntryWire::from(entry), &mut bytes);
        assert_eq!(bytes, DIR_ENTRY_FIXTURE);

        let decoded = DirEntry::from(decode::<DirEntryWire>(&DIR_ENTRY_FIXTURE));
        assert_eq!(decoded, entry);
        assert_eq!(decoded.inode, 0x1234);
        assert_eq!(decoded.name_len, 0x0506);
        assert_eq!(decoded.name_offset, 0x1122_3344);
    }
}
