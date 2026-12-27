//! Byte-slice conversion for ext4's little-endian on-disk records.
//!
//! Each record's native layout is defined once with `#[derive(Endianize)]` beside its
//! parser. `simple_endian` 0.4's `no_std` slice API reads and writes individual fields, so
//! this adapter assembles a generated `*Wire` type from a byte slice and serialises one
//! back without casts or allocation. Byte order and field conversion belong to `Endianize`.

use simple_endian::{FromSlice, LittleEndian, SpecificEndian};

/// A field of a wire record: raw bytes or an endian-wrapped integer.
pub(crate) trait Field: Sized {
    /// Reads the field from the start of `bytes`, or `None` when `bytes` is too short.
    fn read(bytes: &[u8]) -> Option<Self>;

    /// Appends the field's bytes to `out`.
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

impl<T: SpecificEndian<T>> Field for LittleEndian<T>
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
            *field = T::read(bytes.get(i * size_of::<T>()..)?)?;
        }
        Some(fields)
    }

    fn write(&self, out: &mut impl Extend<u8>) {
        for field in self {
            field.write(out);
        }
    }
}

/// Collects the fields of a wire record into its fixed byte array.
pub(crate) struct Sink<'a> {
    pub(crate) bytes: &'a mut [u8],
    pub(crate) at: usize,
}

impl Extend<u8> for Sink<'_> {
    fn extend<T: IntoIterator<Item = u8>>(&mut self, iter: T) {
        for byte in iter {
            self.bytes[self.at] = byte;
            self.at += 1;
        }
    }
}

/// Reads a wire field at `at` in `bytes`, or `None` when it is too short.
pub(crate) fn read_field<T: Field>(bytes: &[u8], at: usize) -> Option<T> {
    T::read(bytes.get(at..)?)
}

/// Writes a wire field at `at` in `bytes`.
///
/// # Panics
///
/// Panics if `bytes` is too short to hold the field.
pub(crate) fn write_field<T: Field>(bytes: &mut [u8], at: usize, field: &T) {
    let mut sink = Sink { bytes, at };
    field.write(&mut sink);
}
