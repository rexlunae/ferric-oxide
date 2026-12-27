//! Private little-endian wire records for the SBOM identity hashes.
//!
//! Build and system SBOMs have no timestamp; their serial number is a UUID
//! taken from a BLAKE3 hash of a canonical byte stream. Fixed-width values in
//! that stream are defined once as `simple_endian` records with
//! `#[derive(Endianize)]` and `#[endian(le)]`, then encoded and decoded
//! through simple_endian's `FromSlice` slice codec. Generated wire types keep
//! the exact little-endian layout the serials have always been derived from.

use core::mem::{offset_of, size_of};

use simple_endian::{Endianize, FromSlice};

/// A little-endian `u64` length or count prefix in an identity hash input.
#[derive(Endianize, Clone, Copy, Debug, PartialEq, Eq)]
#[endian(le)]
#[repr(C)]
pub(crate) struct LengthPrefix {
    /// The length or count.
    pub(crate) value: u64,
}

/// The bytes of a [`LengthPrefix`].
const LENGTH_PREFIX_BYTES: usize = size_of::<LengthPrefixWire>();
const _: () = {
    assert!(LENGTH_PREFIX_BYTES == size_of::<u64>());
    assert!(offset_of!(LengthPrefixWire, value) == 0);
};

impl LengthPrefix {
    /// The prefix for `value`.
    pub(crate) fn new(value: u64) -> Self {
        Self { value }
    }

    /// The prefix's little-endian bytes.
    pub(crate) fn bytes(self) -> [u8; LENGTH_PREFIX_BYTES] {
        let wire = LengthPrefixWire::from(self);
        let mut bytes = [0; LENGTH_PREFIX_BYTES];
        put(&mut bytes, offset_of!(LengthPrefixWire, value), wire.value);
        bytes
    }

    /// Reads a prefix from its little-endian bytes.
    #[cfg(test)]
    pub(crate) fn read(bytes: &[u8; LENGTH_PREFIX_BYTES]) -> Self {
        LengthPrefixWire {
            value: field(bytes, offset_of!(LengthPrefixWire, value)),
        }
        .into()
    }
}

/// The endian-sensitive fields of a file in a system SBOM identity: mode
/// then size, packed little-endian with no padding.
#[derive(Endianize, Clone, Copy, Debug, PartialEq, Eq)]
#[endian(le)]
#[repr(C, packed)]
pub(crate) struct FileMetadata {
    /// Permission bits (`0o7777` mask).
    pub(crate) mode: u32,
    /// Size in bytes.
    pub(crate) size: u64,
}

/// The bytes of a [`FileMetadata`].
const FILE_METADATA_BYTES: usize = size_of::<FileMetadataWire>();
const _: () = {
    assert!(FILE_METADATA_BYTES == size_of::<u32>() + size_of::<u64>());
    assert!(offset_of!(FileMetadataWire, mode) == 0);
    assert!(offset_of!(FileMetadataWire, size) == size_of::<u32>());
};

impl FileMetadata {
    /// The metadata's little-endian bytes.
    pub(crate) fn bytes(self) -> [u8; FILE_METADATA_BYTES] {
        let wire = FileMetadataWire::from(self);
        let mut bytes = [0; FILE_METADATA_BYTES];
        put(&mut bytes, offset_of!(FileMetadataWire, mode), wire.mode);
        put(&mut bytes, offset_of!(FileMetadataWire, size), wire.size);
        bytes
    }

    /// Reads metadata from its little-endian bytes.
    #[cfg(test)]
    pub(crate) fn read(bytes: &[u8; FILE_METADATA_BYTES]) -> Self {
        FileMetadataWire {
            mode: field(bytes, offset_of!(FileMetadataWire, mode)),
            size: field(bytes, offset_of!(FileMetadataWire, size)),
        }
        .into()
    }
}

/// Hashes a little-endian `u64` length or count into an identity hash.
pub(crate) fn hash_length(hasher: &mut blake3::Hasher, length: u64) {
    hasher.update(&LengthPrefix::new(length).bytes());
}

/// Hashes a little-endian byte length followed by `text`'s bytes.
pub(crate) fn hash_text(hasher: &mut blake3::Hasher, text: &str) {
    hash_length(hasher, text.len() as u64);
    hasher.update(text.as_bytes());
}

/// Reads one endian-wrapped field from its offset in a fixed record.
#[cfg(test)]
fn field<T: FromSlice>(bytes: &[u8], offset: usize) -> T {
    T::read_from_slice(&bytes[offset..]).expect("a wire field fits its fixed-size record")
}

/// Writes one endian-wrapped field at its offset in a fixed record.
fn put<T: FromSlice>(bytes: &mut [u8], offset: usize, value: T) {
    let mut sink = Sink {
        bytes: &mut bytes[offset..],
        written: 0,
    };
    value
        .write_to_extend(&mut sink)
        .expect("a wire field fits its fixed-size record");
    assert_eq!(
        sink.written,
        size_of::<T>(),
        "a wire field writes its whole fixed width"
    );
}

/// Collects a field's little-endian bytes into a fixed record.
struct Sink<'a> {
    bytes: &'a mut [u8],
    written: usize,
}

impl Extend<u8> for Sink<'_> {
    fn extend<T: IntoIterator<Item = u8>>(&mut self, iter: T) {
        for byte in iter {
            self.bytes[self.written] = byte;
            self.written += 1;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn length_prefix_has_literal_little_endian_bytes() {
        let prefix = LengthPrefix::new(0x0102_0304_0506_0708);
        let fixture = [0x08, 0x07, 0x06, 0x05, 0x04, 0x03, 0x02, 0x01];
        assert_eq!(prefix.bytes(), fixture);
        assert_eq!(LengthPrefix::read(&fixture), prefix);
    }

    #[test]
    fn file_metadata_has_literal_little_endian_bytes() {
        let metadata = FileMetadata {
            mode: 0x1122_3344,
            size: 0x0102_0304_0506_0708,
        };
        let fixture = [
            0x44, 0x33, 0x22, 0x11, // mode
            0x08, 0x07, 0x06, 0x05, 0x04, 0x03, 0x02, 0x01, // size
        ];
        assert_eq!(metadata.bytes(), fixture);
        assert_eq!(FileMetadata::read(&fixture), metadata);
    }
}
