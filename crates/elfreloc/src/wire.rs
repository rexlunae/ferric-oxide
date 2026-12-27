//! Little-endian byte-slice codec for ELF records.
//!
//! Each record's native layout is defined once with `#[derive(Endianize)]` beside its
//! parser. `simple_endian` 0.4's allocation-free `no_std` slice API reads and writes
//! individual fields, so this adapter assembles a generated `*Wire` type from a byte slice
//! and serialises a field back without casts or allocation. Byte order and field widths
//! belong to the derive.

use core::mem::size_of;

use simple_endian::{EndianRepr, FromSlice, LittleEndian, SpecificEndian};

/// A field of a wire record: raw bytes or an endian-wrapped integer.
pub(crate) trait Field: Sized {
    /// Reads the field from the start of `bytes`, or `None` when `bytes` is too short.
    fn read(bytes: &[u8]) -> Option<Self>;

    /// Appends the field's little-endian bytes to `out`.
    #[cfg(test)]
    fn write(&self, out: &mut impl Extend<u8>);
}

impl Field for u8 {
    fn read(bytes: &[u8]) -> Option<Self> {
        bytes.first().copied()
    }

    #[cfg(test)]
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

    #[cfg(test)]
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

    #[cfg(test)]
    fn write(&self, out: &mut impl Extend<u8>) {
        for field in self {
            field.write(out);
        }
    }
}

/// Adapts a fixed record buffer to `simple_endian`'s allocation-free writer.
pub(crate) struct SliceSink<'a> {
    /// The destination bytes.
    pub(crate) bytes: &'a mut [u8],
    /// How many bytes have been written.
    pub(crate) at: usize,
}

impl Extend<u8> for SliceSink<'_> {
    fn extend<T: IntoIterator<Item = u8>>(&mut self, iter: T) {
        for byte in iter {
            self.bytes[self.at] = byte;
            self.at += 1;
        }
    }
}

/// Writes `value` as little-endian into the start of `out`.
///
/// Returns `false` if `out` is shorter than the value's width.
pub(crate) fn write_le<T>(value: T, out: &mut [u8]) -> bool
where
    T: SpecificEndian<T> + Copy + EndianRepr,
{
    let width = size_of::<T>();
    if out.len() < width {
        return false;
    }
    let mut sink = SliceSink {
        bytes: &mut out[..width],
        at: 0,
    };
    if LittleEndian::from(value)
        .write_to_extend(&mut sink)
        .is_err()
    {
        return false;
    }
    sink.at == width
}

/// Reads a little-endian integer of type `T` from the start of `bytes`.
pub(crate) fn read_le<T>(bytes: &[u8]) -> Option<T>
where
    T: SpecificEndian<T> + Copy + EndianRepr,
{
    Some(LittleEndian::<T>::read_from_slice(bytes).ok()?.to_native())
}

/// Defines a fixed little-endian ELF record: its native layout, the generated wire type,
/// and conversions between the record's bytes and its native fields.
macro_rules! record {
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
                    }
                    .into(),
                )
            }

            /// The record's little-endian bytes.
            #[cfg(test)]
            fn bytes(self) -> [u8; $size] {
                let wire = $wire::from(self);
                let mut out = [0u8; $size];
                let mut sink = $crate::wire::SliceSink {
                    bytes: &mut out,
                    at: 0,
                };
                $($crate::wire::Field::write(&wire.$field, &mut sink);)*
                let written = sink.at;
                assert_eq!(written, $size);
                out
            }
        }
    };
}

pub(crate) use record;
