//! Fixed-layout wire records and `no_std` byte-slice codecs.
//!
//! Every fixed-endian record in this crate is defined once with
//! `#[derive(simple_endian::Endianize)]` and `#[endian(le)]`; the generated `*Wire` types
//! hold the endian-wrapped fields. `simple_endian` 0.4's `FromSlice` codec covers single
//! values, so this module adapts a fixed record's bytes field by field without casts or
//! allocation. Byte order and field conversion belong to `Endianize` and `FromSlice`.
//!
//! The helpers also read and write single little-endian 64-bit words for the record streams
//! and byte rings that are not structs. Atomic ring and region words keep their native
//! numeric values; a word crosses to bytes little-endian only at a byte boundary.

use core::mem::size_of;

use simple_endian::{FromSlice, LittleEndian};

/// A field of a fixed wire record: raw bytes or an endian-wrapped integer.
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

/// Reads a little-endian 64-bit word from the start of `bytes`, or `None` when it is too
/// short.
pub(crate) fn read_word(bytes: &[u8]) -> Option<u64> {
    Some(
        LittleEndian::<u64>::read_from_slice(bytes)
            .ok()?
            .to_native(),
    )
}

/// Writes `value` as a little-endian 64-bit word into the start of `bytes`.
///
/// # Panics
///
/// Panics when `bytes` is shorter than [`size_of::<u64>()`].
pub(crate) fn write_word(value: u64, bytes: &mut [u8]) {
    let mut sink = Sink { bytes, at: 0 };
    LittleEndian::<u64>::from(value)
        .write_to_extend(&mut sink)
        .expect("a u64 fits its eight little-endian bytes");
    assert_eq!(sink.at, size_of::<u64>(), "a word fills eight bytes");
}

/// The little-endian bytes of a 64-bit word.
pub(crate) fn word_bytes(value: u64) -> [u8; size_of::<u64>()] {
    let mut out = [0; size_of::<u64>()];
    write_word(value, &mut out);
    out
}

/// Defines a fixed little-endian wire record: its native layout, the generated `*Wire` type,
/// and conversions between the record's bytes and its native fields.
macro_rules! wire_record {
    ($(#[$meta:meta])* $name:ident, $wire:ident, $size:expr, { $($field:ident: $ty:tt),* $(,)? }) => {
        $(#[$meta])*
        #[derive(simple_endian::Endianize, Clone, Copy, Debug, PartialEq, Eq)]
        #[endian(le)]
        #[repr(C)]
        struct $name {
            $($field: $ty,)*
        }

        const _: () = {
            assert!(core::mem::size_of::<$wire>() == $size);
            assert!(core::mem::size_of::<$wire>() == 0 $(+ core::mem::size_of::<$ty>())*);
        };

        impl $name {
            /// Reads the record from the start of `bytes`, or `None` when it is too short.
            fn read(bytes: &[u8]) -> Option<Self> {
                let bytes = bytes.get(..core::mem::size_of::<$wire>())?;
                Some(
                    $wire {
                        $($field: $crate::wire::Field::read(
                            &bytes[core::mem::offset_of!($wire, $field)..],
                        )?,)*
                    }.into(),
                )
            }

            /// The record's little-endian bytes.
            fn write(self) -> [u8; $size] {
                let wire = $wire::from(self);
                let mut out = [0u8; $size];
                let mut sink = $crate::wire::Sink { bytes: &mut out, at: 0 };
                $($crate::wire::Field::write(&wire.$field, &mut sink);)*
                assert_eq!(sink.at, $size);
                out
            }
        }
    };
}

pub(crate) use wire_record;
