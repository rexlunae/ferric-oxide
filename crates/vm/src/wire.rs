//! Byte-slice conversion for the fixed little-endian wire records in this crate.
//!
//! Each wire layout is defined once with `#[derive(simple_endian::Endianize)]` and
//! `#[endian(le)]`; the generated `*Wire` type holds the endian-wrapped fields.
//! `simple_endian` 0.4's `no_std` `FromSlice` codec reads and writes single values, so this
//! module adapts a record's bytes field by field without casts or allocation. Byte order and
//! field conversion belong to `Endianize` and `FromSlice`.

use core::mem::size_of;

use simple_endian::{FromSlice, LittleEndian, SpecificEndian};

/// A field of a generated wire layout: raw bytes or a little-endian integer.
pub(crate) trait Field: Sized {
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
pub(crate) fn field<F: Field>(bytes: &[u8], at: usize) -> F {
    F::read(&bytes[at..]).expect("a wire field fits inside its fixed record")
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

/// Writes one wire field at its generated offset in a fixed record.
pub(crate) fn put<F: Field>(field: &F, bytes: &mut [u8], at: usize) {
    let mut sink = Sink {
        bytes: &mut bytes[at..],
        written: 0,
    };
    field.write(&mut sink);
    assert_eq!(
        sink.written,
        size_of::<F>(),
        "a wire field writes its whole fixed width"
    );
}
