//! Structures the imports write into linear memory.
//!
//! Each is a fixed sequence of little-endian fields and zero padding, encoded into a byte
//! array of its `SIZE`, so a guest of either memory width reads it the same way. Each wire
//! layout is defined once with `simple_endian`'s `#[derive(Endianize)]`; its generated
//! `*Wire` type and allocation-free slice codec do the field conversions. Guests decode
//! them with the matching `decode`.

use core::mem::{offset_of, size_of};

use simple_endian::{Endianize, FromSlice, LittleEndian};

use crate::errno::Errno;

/// A time: seconds and nanoseconds (16 bytes).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Timespec {
    /// Seconds.
    pub seconds: i64,
    /// Nanoseconds, `0..1_000_000_000`.
    pub nanoseconds: u32,
}

/// The little-endian wire layout of [`Timespec`]: two fields and four zero bytes.
#[derive(Endianize)]
#[endian(le)]
#[repr(C)]
struct TimespecLayout {
    /// The seconds as a two's-complement bit pattern; `simple_endian` 0.4's `no_std` slice
    /// codec implements the unsigned integer widths.
    seconds: u64,
    nanoseconds: u32,
    reserved: [u8; 4],
}

const _: () = assert!(size_of::<TimespecLayoutWire>() == Timespec::SIZE);

impl TimespecLayout {
    /// Reads the wire layout from its fixed-size bytes.
    fn read(bytes: &[u8; Timespec::SIZE]) -> Self {
        let wire = TimespecLayoutWire {
            seconds: read_field(bytes, offset_of!(TimespecLayoutWire, seconds)),
            nanoseconds: read_field(bytes, offset_of!(TimespecLayoutWire, nanoseconds)),
            reserved: read_field(bytes, offset_of!(TimespecLayoutWire, reserved)),
        };
        wire.into()
    }

    /// Writes the wire layout into its fixed-size bytes.
    fn bytes(self) -> [u8; Timespec::SIZE] {
        let wire = TimespecLayoutWire::from(self);
        let mut out = [0; Timespec::SIZE];
        let mut at = 0;
        put_field(&wire.seconds, &mut out, &mut at);
        put_field(&wire.nanoseconds, &mut out, &mut at);
        put_field(&wire.reserved, &mut out, &mut at);
        out
    }
}

impl Timespec {
    /// The encoded size.
    pub const SIZE: usize = 16;

    /// The encoding: `seconds: i64`, `nanoseconds: u32`, four zero bytes.
    pub fn encode(self) -> [u8; Self::SIZE] {
        TimespecLayout {
            seconds: self.seconds as u64,
            nanoseconds: self.nanoseconds,
            reserved: [0; 4],
        }
        .bytes()
    }

    /// Decodes one, as `futimens` reads them from a guest.
    ///
    /// # Errors
    ///
    /// [`Errno::EINVAL`] if the nanoseconds are out of range or the padding is not zero.
    pub fn decode(bytes: &[u8; Self::SIZE]) -> Result<Self, Errno> {
        let layout = TimespecLayout::read(bytes);
        if layout.nanoseconds >= 1_000_000_000 || layout.reserved != [0; 4] {
            return Err(Errno::EINVAL);
        }
        Ok(Self {
            seconds: layout.seconds as i64,
            nanoseconds: layout.nanoseconds,
        })
    }
}

/// What `fstat` writes (88 bytes).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Stat {
    /// Device id.
    pub dev: u64,
    /// Inode number.
    pub ino: u64,
    /// File type and permission bits, as Redox's `st_mode`.
    pub mode: u32,
    /// Hard links.
    pub nlink: u32,
    /// Owner.
    pub uid: u32,
    /// Group.
    pub gid: u32,
    /// Size in bytes.
    pub size: u64,
    /// Preferred I/O block size.
    pub blksize: u32,
    /// Blocks of 512 bytes allocated.
    pub blocks: u64,
    /// Last access.
    pub atime: Timespec,
    /// Last modification.
    pub mtime: Timespec,
}

/// The little-endian wire layout of [`Stat`]: the fields in order, with four zero bytes after
/// `blksize` and one [`Timespec`] layout each for `atime` and `mtime`.
#[derive(Endianize)]
#[endian(le)]
#[repr(C)]
struct StatLayout {
    dev: u64,
    ino: u64,
    mode: u32,
    nlink: u32,
    uid: u32,
    gid: u32,
    size: u64,
    blksize: u32,
    reserved: [u8; 4],
    blocks: u64,
    atime: [u8; Timespec::SIZE],
    mtime: [u8; Timespec::SIZE],
}

const _: () = assert!(size_of::<StatLayoutWire>() == Stat::SIZE);

impl StatLayout {
    /// Reads the wire layout from its fixed-size bytes.
    fn read(bytes: &[u8; Stat::SIZE]) -> Self {
        let wire = StatLayoutWire {
            dev: read_field(bytes, offset_of!(StatLayoutWire, dev)),
            ino: read_field(bytes, offset_of!(StatLayoutWire, ino)),
            mode: read_field(bytes, offset_of!(StatLayoutWire, mode)),
            nlink: read_field(bytes, offset_of!(StatLayoutWire, nlink)),
            uid: read_field(bytes, offset_of!(StatLayoutWire, uid)),
            gid: read_field(bytes, offset_of!(StatLayoutWire, gid)),
            size: read_field(bytes, offset_of!(StatLayoutWire, size)),
            blksize: read_field(bytes, offset_of!(StatLayoutWire, blksize)),
            reserved: read_field(bytes, offset_of!(StatLayoutWire, reserved)),
            blocks: read_field(bytes, offset_of!(StatLayoutWire, blocks)),
            atime: read_field(bytes, offset_of!(StatLayoutWire, atime)),
            mtime: read_field(bytes, offset_of!(StatLayoutWire, mtime)),
        };
        wire.into()
    }

    /// Writes the wire layout into its fixed-size bytes.
    fn bytes(self) -> [u8; Stat::SIZE] {
        let wire = StatLayoutWire::from(self);
        let mut out = [0; Stat::SIZE];
        let mut at = 0;
        put_field(&wire.dev, &mut out, &mut at);
        put_field(&wire.ino, &mut out, &mut at);
        put_field(&wire.mode, &mut out, &mut at);
        put_field(&wire.nlink, &mut out, &mut at);
        put_field(&wire.uid, &mut out, &mut at);
        put_field(&wire.gid, &mut out, &mut at);
        put_field(&wire.size, &mut out, &mut at);
        put_field(&wire.blksize, &mut out, &mut at);
        put_field(&wire.reserved, &mut out, &mut at);
        put_field(&wire.blocks, &mut out, &mut at);
        put_field(&wire.atime, &mut out, &mut at);
        put_field(&wire.mtime, &mut out, &mut at);
        out
    }
}

impl Stat {
    /// The encoded size.
    pub const SIZE: usize = 88;

    /// The encoding, in field order (`blksize` followed by four zero bytes).
    pub fn encode(&self) -> [u8; Self::SIZE] {
        StatLayout {
            dev: self.dev,
            ino: self.ino,
            mode: self.mode,
            nlink: self.nlink,
            uid: self.uid,
            gid: self.gid,
            size: self.size,
            blksize: self.blksize,
            reserved: [0; 4],
            blocks: self.blocks,
            atime: self.atime.encode(),
            mtime: self.mtime.encode(),
        }
        .bytes()
    }

    /// Decodes one, as guest bindings do.
    ///
    /// # Errors
    ///
    /// [`Errno::EINVAL`] if a time or the padding is invalid.
    pub fn decode(bytes: &[u8; Self::SIZE]) -> Result<Self, Errno> {
        let layout = StatLayout::read(bytes);
        if layout.reserved != [0; 4] {
            return Err(Errno::EINVAL);
        }
        Ok(Self {
            dev: layout.dev,
            ino: layout.ino,
            mode: layout.mode,
            nlink: layout.nlink,
            uid: layout.uid,
            gid: layout.gid,
            size: layout.size,
            blksize: layout.blksize,
            blocks: layout.blocks,
            atime: Timespec::decode(&layout.atime)?,
            mtime: Timespec::decode(&layout.mtime)?,
        })
    }
}

/// What `fstatvfs` writes (48 bytes).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct StatVfs {
    /// Block size.
    pub block_size: u64,
    /// Total blocks.
    pub blocks: u64,
    /// Free blocks.
    pub blocks_free: u64,
    /// Blocks available to unprivileged users.
    pub blocks_available: u64,
    /// Total inodes, or 0 if the file system does not count them.
    pub files: u64,
    /// Free inodes.
    pub files_free: u64,
}

/// The little-endian wire layout of [`StatVfs`]: six `u64` fields in order.
#[derive(Endianize)]
#[endian(le)]
#[repr(C)]
struct StatVfsLayout {
    block_size: u64,
    blocks: u64,
    blocks_free: u64,
    blocks_available: u64,
    files: u64,
    files_free: u64,
}

const _: () = assert!(size_of::<StatVfsLayoutWire>() == StatVfs::SIZE);

impl StatVfsLayout {
    /// Reads the wire layout from its fixed-size bytes.
    fn read(bytes: &[u8; StatVfs::SIZE]) -> Self {
        let wire = StatVfsLayoutWire {
            block_size: read_field(bytes, offset_of!(StatVfsLayoutWire, block_size)),
            blocks: read_field(bytes, offset_of!(StatVfsLayoutWire, blocks)),
            blocks_free: read_field(bytes, offset_of!(StatVfsLayoutWire, blocks_free)),
            blocks_available: read_field(bytes, offset_of!(StatVfsLayoutWire, blocks_available)),
            files: read_field(bytes, offset_of!(StatVfsLayoutWire, files)),
            files_free: read_field(bytes, offset_of!(StatVfsLayoutWire, files_free)),
        };
        wire.into()
    }

    /// Writes the wire layout into its fixed-size bytes.
    fn bytes(self) -> [u8; StatVfs::SIZE] {
        let wire = StatVfsLayoutWire::from(self);
        let mut out = [0; StatVfs::SIZE];
        let mut at = 0;
        put_field(&wire.block_size, &mut out, &mut at);
        put_field(&wire.blocks, &mut out, &mut at);
        put_field(&wire.blocks_free, &mut out, &mut at);
        put_field(&wire.blocks_available, &mut out, &mut at);
        put_field(&wire.files, &mut out, &mut at);
        put_field(&wire.files_free, &mut out, &mut at);
        out
    }
}

impl StatVfs {
    /// The encoded size.
    pub const SIZE: usize = 48;

    /// The encoding, six `u64`s in field order.
    pub fn encode(&self) -> [u8; Self::SIZE] {
        StatVfsLayout {
            block_size: self.block_size,
            blocks: self.blocks,
            blocks_free: self.blocks_free,
            blocks_available: self.blocks_available,
            files: self.files,
            files_free: self.files_free,
        }
        .bytes()
    }

    /// Decodes one.
    pub fn decode(bytes: &[u8; Self::SIZE]) -> Self {
        let layout = StatVfsLayout::read(bytes);
        Self {
            block_size: layout.block_size,
            blocks: layout.blocks,
            blocks_free: layout.blocks_free,
            blocks_available: layout.blocks_available,
            files: layout.files,
            files_free: layout.files_free,
        }
    }
}

/// A field of a generated wire layout: raw bytes or a little-endian integer.
trait Field: Sized {
    /// Reads the field from the start of `bytes`, or `None` when `bytes` is too short.
    fn read(bytes: &[u8]) -> Option<Self>;

    /// Appends the field's little-endian bytes to `out`.
    fn write(&self, out: &mut impl Extend<u8>);
}

impl Field for u8 {
    fn read(bytes: &[u8]) -> Option<Self> {
        bytes.first().copied()
    }

    fn write(&self, out: &mut impl Extend<u8>) {
        out.extend([*self]);
    }
}

impl<T: simple_endian::SpecificEndian<T>> Field for LittleEndian<T>
where
    Self: FromSlice,
{
    fn read(bytes: &[u8]) -> Option<Self> {
        Self::read_from_slice(bytes).ok()
    }

    fn write(&self, out: &mut impl Extend<u8>) {
        self.write_to_extend(out)
            .expect("a fixed-width integer field always fits its little-endian bytes");
    }
}

impl<T: Field + Copy + Default, const N: usize> Field for [T; N] {
    fn read(bytes: &[u8]) -> Option<Self> {
        let mut fields = [T::default(); N];
        for (i, field) in fields.iter_mut().enumerate() {
            let offset = i.checked_mul(size_of::<T>())?;
            *field = T::read(bytes.get(offset..)?)?;
        }
        Some(fields)
    }

    fn write(&self, out: &mut impl Extend<u8>) {
        for field in self {
            field.write(out);
        }
    }
}

/// Reads one wire field at its generated offset in a fixed record.
fn read_field<F: Field, const N: usize>(bytes: &[u8; N], at: usize) -> F {
    F::read(&bytes[at..]).expect("a generated wire field fits inside its fixed record")
}

/// Adapts a fixed record buffer to `simple_endian`'s allocation-free writer.
struct Sink<'a> {
    bytes: &'a mut [u8],
    written: usize,
}

impl Extend<u8> for Sink<'_> {
    fn extend<T: IntoIterator<Item = u8>>(&mut self, bytes: T) {
        for byte in bytes {
            self.bytes[self.written] = byte;
            self.written += 1;
        }
    }
}

/// Writes one wire field into `out` at `at` and advances `at`.
fn put_field<F: Field>(field: &F, out: &mut [u8], at: &mut usize) {
    let mut sink = Sink {
        bytes: &mut out[*at..],
        written: 0,
    };
    field.write(&mut sink);
    *at += sink.written;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn structures_round_trip_with_fixed_bytes() {
        let time = Timespec {
            seconds: -2,
            nanoseconds: 999_999_999,
        };
        assert_eq!(Timespec::decode(&time.encode()), Ok(time));
        assert_eq!(
            time.encode(),
            [
                0xfe, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xc9, 0x9a, 0x3b, 0, 0, 0, 0
            ]
        );
        let mut bad = time.encode();
        bad[12] = 1;
        assert_eq!(Timespec::decode(&bad), Err(Errno::EINVAL));
        let too_many = Timespec {
            seconds: 0,
            nanoseconds: 1_000_000_000,
        };
        assert_eq!(Timespec::decode(&too_many.encode()), Err(Errno::EINVAL));

        let stat = Stat {
            dev: 1,
            ino: 2,
            mode: 0o100644,
            nlink: 1,
            uid: 1000,
            gid: 1000,
            size: 4096,
            blksize: 4096,
            blocks: 8,
            atime: time,
            mtime: Timespec {
                seconds: 7,
                nanoseconds: 0,
            },
        };
        let bytes = stat.encode();
        assert_eq!(Stat::decode(&bytes), Ok(stat));
        assert_eq!(&bytes[16..20], &[0xa4, 0x81, 0, 0]);
        assert_eq!(&bytes[48..56], &[8, 0, 0, 0, 0, 0, 0, 0]);
        assert_eq!(&bytes[72..80], &[7, 0, 0, 0, 0, 0, 0, 0]);

        let vfs = StatVfs {
            block_size: 4096,
            blocks: 10,
            blocks_free: 5,
            blocks_available: 4,
            files: 0,
            files_free: 0,
        };
        assert_eq!(StatVfs::decode(&vfs.encode()), vfs);
    }

    #[test]
    fn timespec_has_exact_little_endian_bytes() {
        let time = Timespec {
            seconds: 0x0102_0304_0506_0708,
            nanoseconds: 0x1122_3344,
        };
        let fixture = [
            0x08, 0x07, 0x06, 0x05, 0x04, 0x03, 0x02, 0x01, // seconds
            0x44, 0x33, 0x22, 0x11, // nanoseconds
            0x00, 0x00, 0x00, 0x00, // reserved
        ];
        assert_eq!(time.encode(), fixture);
        assert_eq!(Timespec::decode(&fixture), Ok(time));
    }

    #[test]
    fn stat_has_exact_little_endian_bytes() {
        let stat = Stat {
            dev: 0x0102_0304_0506_0708,
            ino: 0x1112_1314_1516_1718,
            mode: 0x2122_2324,
            nlink: 0x3132_3334,
            uid: 0x4142_4344,
            gid: 0x5152_5354,
            size: 0x6162_6364_6566_6768,
            blksize: 0x7172_7374,
            blocks: 0x2122_2324_2526_2728,
            atime: Timespec {
                seconds: 0x3132_3334_3536_3738,
                nanoseconds: 0x1122_3344,
            },
            mtime: Timespec {
                seconds: 0x5152_5354_5556_5758,
                nanoseconds: 0x0102_0304,
            },
        };
        let fixture = [
            0x08, 0x07, 0x06, 0x05, 0x04, 0x03, 0x02, 0x01, // dev
            0x18, 0x17, 0x16, 0x15, 0x14, 0x13, 0x12, 0x11, // ino
            0x24, 0x23, 0x22, 0x21, // mode
            0x34, 0x33, 0x32, 0x31, // nlink
            0x44, 0x43, 0x42, 0x41, // uid
            0x54, 0x53, 0x52, 0x51, // gid
            0x68, 0x67, 0x66, 0x65, 0x64, 0x63, 0x62, 0x61, // size
            0x74, 0x73, 0x72, 0x71, // blksize
            0x00, 0x00, 0x00, 0x00, // reserved
            0x28, 0x27, 0x26, 0x25, 0x24, 0x23, 0x22, 0x21, // blocks
            0x38, 0x37, 0x36, 0x35, 0x34, 0x33, 0x32, 0x31, // atime.seconds
            0x44, 0x33, 0x22, 0x11, // atime.nanoseconds
            0x00, 0x00, 0x00, 0x00, // atime.reserved
            0x58, 0x57, 0x56, 0x55, 0x54, 0x53, 0x52, 0x51, // mtime.seconds
            0x04, 0x03, 0x02, 0x01, // mtime.nanoseconds
            0x00, 0x00, 0x00, 0x00, // mtime.reserved
        ];
        assert_eq!(stat.encode(), fixture);
        assert_eq!(Stat::decode(&fixture), Ok(stat));

        let mut bad = fixture;
        bad[44] = 1;
        assert_eq!(Stat::decode(&bad), Err(Errno::EINVAL));
        bad = fixture;
        bad[68] = 1;
        assert_eq!(Stat::decode(&bad), Err(Errno::EINVAL));
    }

    #[test]
    fn stat_vfs_has_exact_little_endian_bytes() {
        let vfs = StatVfs {
            block_size: 0x0102_0304_0506_0708,
            blocks: 0x1112_1314_1516_1718,
            blocks_free: 0x2122_2324_2526_2728,
            blocks_available: 0x3132_3334_3536_3738,
            files: 0x4142_4344_4546_4748,
            files_free: 0x5152_5354_5556_5758,
        };
        let fixture = [
            0x08, 0x07, 0x06, 0x05, 0x04, 0x03, 0x02, 0x01, // block_size
            0x18, 0x17, 0x16, 0x15, 0x14, 0x13, 0x12, 0x11, // blocks
            0x28, 0x27, 0x26, 0x25, 0x24, 0x23, 0x22, 0x21, // blocks_free
            0x38, 0x37, 0x36, 0x35, 0x34, 0x33, 0x32, 0x31, // blocks_available
            0x48, 0x47, 0x46, 0x45, 0x44, 0x43, 0x42, 0x41, // files
            0x58, 0x57, 0x56, 0x55, 0x54, 0x53, 0x52, 0x51, // files_free
        ];
        assert_eq!(vfs.encode(), fixture);
        assert_eq!(StatVfs::decode(&fixture), vfs);
    }
}
