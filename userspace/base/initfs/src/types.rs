//! On-disk initfs record layout.
//!
//! Multi-byte fields are little-endian `simple_endian` words, so the wire format lives in
//! the types: [`U16`], [`U32`] and [`U64`] wrap [`simple_endian::LittleEndian`] values and
//! the packed records hold those wrappers directly. Reading a record through `plain` thus
//! sees the exact little-endian bytes the bootloader and initfs tooling share.
//!
//! The word accessors are no longer `const` functions because `simple_endian`'s conversion
//! methods are not `const`; their names and signatures are unchanged.

use core::mem::offset_of;

use simple_endian::LittleEndian;

/// The width of the image magic in bytes.
pub const MAGIC_LEN: usize = 8;
/// The magic that starts every initfs image.
pub const MAGIC: [u8; MAGIC_LEN] = *b"RedoxFtw";

/// A little-endian 16-bit word in its on-disk representation.
#[repr(C, packed)]
#[derive(Clone, Copy, Default)]
pub struct U16(LittleEndian<u16>);

impl U16 {
    /// Returns the word in host byte order.
    #[inline]
    pub fn get(self) -> u16 {
        let raw: LittleEndian<u16> = self.0;
        raw.to_native()
    }

    /// Encodes `primitive` in little-endian byte order.
    #[inline]
    pub fn new(primitive: u16) -> Self {
        Self(LittleEndian::from(primitive))
    }
}

impl From<u16> for U16 {
    fn from(primitive: u16) -> Self {
        Self::new(primitive)
    }
}

impl From<U16> for u16 {
    fn from(wrapper: U16) -> Self {
        wrapper.get()
    }
}

impl core::fmt::Debug for U16 {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "{:#0width$x}", self.get(), width = 2 * size_of::<u16>())
    }
}

// SAFETY: every bit pattern is a valid little-endian word and the packed wrapper has no
// padding or invalid representations.
unsafe impl plain::Plain for U16 {}

/// A little-endian 32-bit word in its on-disk representation.
#[repr(C, packed)]
#[derive(Clone, Copy, Default)]
pub struct U32(LittleEndian<u32>);

impl U32 {
    /// Returns the word in host byte order.
    #[inline]
    pub fn get(self) -> u32 {
        let raw: LittleEndian<u32> = self.0;
        raw.to_native()
    }

    /// Encodes `primitive` in little-endian byte order.
    #[inline]
    pub fn new(primitive: u32) -> Self {
        Self(LittleEndian::from(primitive))
    }
}

impl From<u32> for U32 {
    fn from(primitive: u32) -> Self {
        Self::new(primitive)
    }
}

impl From<U32> for u32 {
    fn from(wrapper: U32) -> Self {
        wrapper.get()
    }
}

impl core::fmt::Debug for U32 {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "{:#0width$x}", self.get(), width = 2 * size_of::<u32>())
    }
}

// SAFETY: every bit pattern is a valid little-endian word and the packed wrapper has no
// padding or invalid representations.
unsafe impl plain::Plain for U32 {}

/// A little-endian 64-bit word in its on-disk representation.
#[repr(C, packed)]
#[derive(Clone, Copy, Default)]
pub struct U64(LittleEndian<u64>);

impl U64 {
    /// Returns the word in host byte order.
    #[inline]
    pub fn get(self) -> u64 {
        let raw: LittleEndian<u64> = self.0;
        raw.to_native()
    }

    /// Encodes `primitive` in little-endian byte order.
    #[inline]
    pub fn new(primitive: u64) -> Self {
        Self(LittleEndian::from(primitive))
    }
}

impl From<u64> for U64 {
    fn from(primitive: u64) -> Self {
        Self::new(primitive)
    }
}

impl From<U64> for u64 {
    fn from(wrapper: U64) -> Self {
        wrapper.get()
    }
}

impl core::fmt::Debug for U64 {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "{:#0width$x}", self.get(), width = 2 * size_of::<u64>())
    }
}

// SAFETY: every bit pattern is a valid little-endian word and the packed wrapper has no
// padding or invalid representations.
unsafe impl plain::Plain for U64 {}

/// The initfs image magic.
#[repr(transparent)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Magic(pub [u8; MAGIC_LEN]);

/// A little-endian offset into the initfs image.
#[repr(transparent)]
#[derive(Clone, Copy, Debug)]
pub struct Offset(pub U32);

// SAFETY: the transparent wrapper has the layout of `U32`, with no padding or invalid
// representations.
unsafe impl plain::Plain for Offset {}

/// A little-endian byte length in the initfs image.
#[repr(transparent)]
#[derive(Clone, Copy, Debug)]
pub struct Length(pub U32);

// SAFETY: the transparent wrapper has the layout of `U32`, with no padding or invalid
// representations.
unsafe impl plain::Plain for Length {}

/// The initfs image header.
#[repr(C, packed)]
#[derive(Clone, Copy, Debug)]
pub struct Header {
    /// The image magic, [`MAGIC`].
    pub magic: Magic,
    /// The byte offset of the inode table.
    pub inode_table_offset: Offset,
    /// The total size of the initfs image in bytes.
    pub initfs_size: U64,
    /// The page size the image was built for.
    pub page_size: U16,
    /// The inode number of the root directory.
    pub root_inode: U16,
    /// The number of inodes in the inode table.
    pub inode_count: U16,
    /// The ELF entry point of the bootstrap executable.
    pub bootstrap_entry: U64,
}

const _: () = {
    // Ensure the offsets and sizes used by the bootloader stay stable.
    assert!(offset_of!(Header, bootstrap_entry) == 0x1a);
    assert!(core::mem::size_of::<Header>() == 34);
    assert!(core::mem::size_of::<InodeHeader>() == 12);
    assert!(core::mem::size_of::<DirEntry>() == 8);
};

/// The fixed header of each inode record.
#[repr(C, packed)]
#[derive(Clone, Copy, Debug)]
pub struct InodeHeader {
    /// The [`InodeType`] discriminant.
    pub type_: U32,
    /// The byte length of the inode's contents.
    pub length: Length,
    /// The byte offset of the inode's contents.
    pub offset: Offset,
}

/// The kind of a directory entry's inode.
#[derive(Clone, Copy, Debug)]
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
#[repr(C, packed)]
#[derive(Clone, Copy, Debug)]
pub struct DirEntry {
    /// The inode number the entry names.
    pub inode: U16,
    /// The name length in bytes.
    pub name_len: U16,
    /// The byte offset of the name in the image.
    pub name_offset: Offset,
}

// SAFETY: all fields of the packed record are plain values laid out without padding.
unsafe impl plain::Plain for Header {}
// SAFETY: all fields of the packed record are plain values laid out without padding.
unsafe impl plain::Plain for InodeHeader {}
// SAFETY: all fields of the packed record are plain values laid out without padding.
unsafe impl plain::Plain for DirEntry {}

#[cfg(test)]
mod tests {
    use super::*;

    fn encode<T: plain::Plain + Copy>(value: T, bytes: &mut [u8]) {
        assert_eq!(bytes.len(), core::mem::size_of::<T>());
        *plain::from_mut_bytes::<T>(bytes).expect("fixture has record alignment and size") = value;
    }

    #[test]
    fn word_wrappers_have_literal_little_endian_bytes() {
        let mut u16_bytes = [0_u8; 2];
        encode(U16::new(0x1234), &mut u16_bytes);
        assert_eq!(u16_bytes, [0x34, 0x12]);
        assert_eq!(
            plain::from_bytes::<U16>(&[0x34, 0x12])
                .expect("fixture has word alignment")
                .get(),
            0x1234
        );
        assert_eq!(u16::from(U16::new(0x1234)), 0x1234);
        assert_eq!(U16::from(0x1234).get(), 0x1234);

        let mut u32_bytes = [0_u8; 4];
        encode(U32::new(0x1122_3344), &mut u32_bytes);
        assert_eq!(u32_bytes, [0x44, 0x33, 0x22, 0x11]);
        assert_eq!(
            plain::from_bytes::<U32>(&[0x44, 0x33, 0x22, 0x11])
                .expect("fixture has word alignment")
                .get(),
            0x1122_3344
        );

        let mut u64_bytes = [0_u8; 8];
        encode(U64::new(0x0102_0304_0506_0708), &mut u64_bytes);
        assert_eq!(u64_bytes, [0x08, 0x07, 0x06, 0x05, 0x04, 0x03, 0x02, 0x01]);
        assert_eq!(
            plain::from_bytes::<U64>(&[0x08, 0x07, 0x06, 0x05, 0x04, 0x03, 0x02, 0x01])
                .expect("fixture has word alignment")
                .get(),
            0x0102_0304_0506_0708
        );
    }

    #[test]
    fn offset_and_length_have_literal_little_endian_bytes() {
        let mut offset_bytes = [0_u8; 4];
        encode(Offset(U32::new(0x1122_3344)), &mut offset_bytes);
        assert_eq!(offset_bytes, [0x44, 0x33, 0x22, 0x11]);
        assert_eq!(
            plain::from_bytes::<Offset>(&[0x44, 0x33, 0x22, 0x11])
                .expect("fixture has wrapper alignment")
                .0
                .get(),
            0x1122_3344
        );

        let mut length_bytes = [0_u8; 4];
        encode(Length(U32::new(0x5566_7788)), &mut length_bytes);
        assert_eq!(length_bytes, [0x88, 0x77, 0x66, 0x55]);
        assert_eq!(
            plain::from_bytes::<Length>(&[0x88, 0x77, 0x66, 0x55])
                .expect("fixture has wrapper alignment")
                .0
                .get(),
            0x5566_7788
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
            magic: Magic(MAGIC),
            inode_table_offset: Offset(U32::new(0x1122_3344)),
            initfs_size: U64::new(0x0102_0304_0506_0708),
            page_size: U16::new(0x1000),
            root_inode: U16::new(0x1234),
            inode_count: U16::new(0x00ab),
            bootstrap_entry: U64::new(0x8877_6655_4433_2211),
        };

        let mut bytes = [0_u8; core::mem::size_of::<Header>()];
        encode(header, &mut bytes);
        assert_eq!(bytes, HEADER_FIXTURE);

        let decoded =
            *plain::from_bytes::<Header>(&HEADER_FIXTURE).expect("fixture has header alignment");
        let magic = decoded.magic;
        let inode_table_offset = decoded.inode_table_offset.0.get();
        let initfs_size = decoded.initfs_size.get();
        let page_size = decoded.page_size.get();
        let root_inode = decoded.root_inode.get();
        let inode_count = decoded.inode_count.get();
        let bootstrap_entry = decoded.bootstrap_entry.get();
        assert_eq!(magic, Magic(MAGIC));
        assert_eq!(inode_table_offset, 0x1122_3344);
        assert_eq!(initfs_size, 0x0102_0304_0506_0708);
        assert_eq!(page_size, 0x1000);
        assert_eq!(root_inode, 0x1234);
        assert_eq!(inode_count, 0x00ab);
        assert_eq!(bootstrap_entry, 0x8877_6655_4433_2211);
    }

    const INODE_HEADER_FIXTURE: [u8; 12] = [
        0x04, 0x03, 0x02, 0x01, // type_
        0xdd, 0xcc, 0xbb, 0xaa, // length
        0x44, 0x33, 0x22, 0x11, // offset
    ];

    #[test]
    fn inode_header_has_literal_little_endian_bytes() {
        let inode = InodeHeader {
            type_: U32::new(0x0102_0304),
            length: Length(U32::new(0xaabb_ccdd)),
            offset: Offset(U32::new(0x1122_3344)),
        };

        let mut bytes = [0_u8; core::mem::size_of::<InodeHeader>()];
        encode(inode, &mut bytes);
        assert_eq!(bytes, INODE_HEADER_FIXTURE);

        let decoded = *plain::from_bytes::<InodeHeader>(&INODE_HEADER_FIXTURE)
            .expect("fixture has inode header alignment");
        let type_ = decoded.type_.get();
        let length = decoded.length.0.get();
        let offset = decoded.offset.0.get();
        assert_eq!(type_, 0x0102_0304);
        assert_eq!(length, 0xaabb_ccdd);
        assert_eq!(offset, 0x1122_3344);
    }

    const DIR_ENTRY_FIXTURE: [u8; 8] = [
        0x34, 0x12, // inode
        0x06, 0x05, // name_len
        0x44, 0x33, 0x22, 0x11, // name_offset
    ];

    #[test]
    fn dir_entry_has_literal_little_endian_bytes() {
        let entry = DirEntry {
            inode: U16::new(0x1234),
            name_len: U16::new(0x0506),
            name_offset: Offset(U32::new(0x1122_3344)),
        };

        let mut bytes = [0_u8; core::mem::size_of::<DirEntry>()];
        encode(entry, &mut bytes);
        assert_eq!(bytes, DIR_ENTRY_FIXTURE);

        let decoded = *plain::from_bytes::<DirEntry>(&DIR_ENTRY_FIXTURE)
            .expect("fixture has directory entry alignment");
        let inode = decoded.inode.get();
        let name_len = decoded.name_len.get();
        let name_offset = decoded.name_offset.0.get();
        assert_eq!(inode, 0x1234);
        assert_eq!(name_len, 0x0506);
        assert_eq!(name_offset, 0x1122_3344);
    }
}
