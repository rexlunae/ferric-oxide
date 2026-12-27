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
#[cfg(any(feature = "write", test))]
pub(crate) fn write_field<T: Field>(bytes: &mut [u8], at: usize, field: &T) {
    let mut sink = Sink { bytes, at };
    field.write(&mut sink);
}

/// The little-endian bytes of `value`, for checksums over on-disk integers.
#[cfg(any(feature = "write", test))]
pub(crate) fn u32_bytes(value: u32) -> [u8; 4] {
    let mut out = [0; 4];
    write_field(&mut out, 0, &LittleEndian::from(value));
    out
}

/// Defines a fixed-size little-endian record: its native layout, the generated wire type, and
/// conversions between the record's bytes and its native fields.
///
/// The bracketed attribute list is applied to the byte-encoding methods; records whose
/// encoding is only needed with `write` pass `#[cfg(any(feature = "write", test))]` there so
/// other builds do not carry an unused method.
macro_rules! wire_record {
    (
        $(#[$meta:meta])*
        $vis:vis struct $name:ident, $wire:ident, $size:expr,
        [$(#[$write:meta])*],
        { $($field:ident: $ty:tt),* $(,)? }
    ) => {
        $(#[$meta])*
        #[derive(simple_endian::Endianize, Clone, Copy, Debug, PartialEq, Eq)]
        #[endian(le)]
        #[repr(C)]
        $vis struct $name {
            $(pub(crate) $field: $ty,)*
        }

        impl $name {
            /// Reads the record from the start of `bytes`, or `None` when `bytes` is shorter
            /// than the record.
            pub(crate) fn read(bytes: &[u8]) -> Option<Self> {
                let bytes = bytes.get(..$size)?;
                Some(
                    $wire {
                        $($field: $crate::wire::Field::read(
                            &bytes[core::mem::offset_of!($wire, $field)..],
                        )?,)*
                    }
                    .into(),
                )
            }

            $(#[$write])*
            /// Writes the record to the start of `bytes`, or `None` when `bytes` is shorter
            /// than the record.
            pub(crate) fn write(self, bytes: &mut [u8]) -> Option<()> {
                let bytes = bytes.get_mut(..$size)?;
                let wire: $wire = self.into();
                let mut sink = $crate::wire::Sink { bytes, at: 0 };
                $($crate::wire::Field::write(&wire.$field, &mut sink);)*
                debug_assert_eq!(sink.at, $size);
                Some(())
            }
        }

        const _: () = assert!(core::mem::size_of::<$wire>() == $size);
    };
}

pub(crate) use wire_record;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_u32_checksum_input_is_little_endian() {
        assert_eq!(u32_bytes(0x0102_0304), [4, 3, 2, 1]);
    }
}
