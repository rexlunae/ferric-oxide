//! Little-endian wire helpers for RedoxFS's on-disk fields.
//!
//! RedoxFS stores multi-byte fields in little-endian order. On-disk records
//! whose layout is cast over a block use `simple_endian::LittleEndian<T>`
//! directly, and [`CompressedLen`] declares the compressed-record prefix with
//! `simple_endian::Endianize`. These helpers read and write single fields
//! through simple_endian's `no_std` `FromSlice` codec instead of hand-written
//! byte shifts.

use simple_endian::{Endianize, FromSlice, LittleEndian, SpecificEndian};

/// The two-byte little-endian prefix of a compressed record.
///
/// A compressed record starts with its compressed byte count, so only record
/// sizes up to 64 KiB are supported.
#[derive(Endianize, Clone, Copy, Debug, PartialEq, Eq)]
#[endian(le)]
#[repr(C)]
pub(crate) struct CompressedLen {
    /// Compressed byte count, excluding this prefix.
    pub(crate) len: u16,
}

const _: () = assert!(core::mem::size_of::<CompressedLenWire>() == CompressedLen::SIZE);

impl CompressedLen {
    /// Size of the compressed-length prefix in bytes.
    pub(crate) const SIZE: usize = 2;

    /// Reads the compressed length from the first two bytes of `bytes`.
    pub(crate) fn read(bytes: &[u8]) -> Option<u16> {
        let wire = CompressedLenWire {
            len: read_le::<u16>(bytes.get(..Self::SIZE)?)?,
        };
        Some(Self::from(wire).len)
    }

    /// Writes `self`'s length into the first two bytes of `out`.
    pub(crate) fn write(self, out: &mut [u8]) {
        let out = &mut out[..Self::SIZE];
        let wire = CompressedLenWire::from(self);
        write_le(out, wire.len);
    }
}

/// Collects a fixed-width little-endian field into a fixed byte slice.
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

/// Reads a little-endian field from the start of `bytes`.
pub(crate) fn read_le<T>(bytes: &[u8]) -> Option<LittleEndian<T>>
where
    T: SpecificEndian<T>,
    LittleEndian<T>: FromSlice,
{
    LittleEndian::<T>::read_from_slice(bytes).ok()
}

/// Writes a little-endian field into all of `out`.
pub(crate) fn write_le<T>(out: &mut [u8], value: LittleEndian<T>)
where
    T: SpecificEndian<T>,
    LittleEndian<T>: FromSlice,
{
    let width = out.len();
    let mut sink = Sink { bytes: out, at: 0 };
    value
        .write_to_extend(&mut sink)
        .expect("a fixed-width integer fits its little-endian bytes");
    assert_eq!(
        sink.at, width,
        "a fixed-width integer writes its whole width"
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn u32_little_endian_fixture() {
        assert_eq!(
            read_le::<u32>(&[0x01, 0x02, 0x03, 0x04]).map(u32::from),
            Some(0x0403_0201)
        );
        let mut out = [0; 4];
        write_le(&mut out, LittleEndian::<u32>::from(0x0403_0201));
        assert_eq!(out, [0x01, 0x02, 0x03, 0x04]);
    }

    #[test]
    fn u64_little_endian_fixture() {
        assert_eq!(
            read_le::<u64>(&[0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08]).map(u64::from),
            Some(0x0807_0605_0403_0201)
        );
        let mut out = [0; 8];
        write_le(&mut out, LittleEndian::<u64>::from(0x0807_0605_0403_0201));
        assert_eq!(out, [0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08]);
    }

    #[test]
    fn compressed_len_little_endian_fixture() {
        assert_eq!(CompressedLen::read(&[0x34, 0x12]), Some(0x1234));
        assert_eq!(CompressedLen::read(&[0x34]), None);
        let mut out = [0; 2];
        CompressedLen { len: 0x1234 }.write(&mut out);
        assert_eq!(out, [0x34, 0x12]);
    }
}
