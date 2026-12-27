//! Byte-slice conversion for the flattened device-tree (FDT) big-endian records.
//!
//! Each record's native layout is defined once with `#[derive(Endianize)]` and
//! `#[endian(be)]` beside its parser. `simple_endian` 0.4's `no_std` slice API reads
//! and writes individual fields, so this adapter assembles a generated `*Wire` type from a
//! byte slice and serialises one back without casts or allocation. Byte order and field
//! conversion belong to `Endianize`.

use simple_endian::{BigEndian, FromSlice};

/// A field of a wire record: raw bytes or an endian-wrapped integer.
pub(crate) trait Field: Sized {
    /// Reads the field from the start of `bytes`, or `None` when `bytes` is too short.
    fn read(bytes: &[u8]) -> Option<Self>;

    /// Appends the field's big-endian bytes to `out`.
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

impl<T: simple_endian::SpecificEndian<T>> Field for BigEndian<T>
where
    Self: FromSlice,
{
    fn read(bytes: &[u8]) -> Option<Self> {
        Self::read_from_slice(bytes).ok()
    }

    #[cfg(test)]
    fn write(&self, out: &mut impl Extend<u8>) {
        self.write_to_extend(out)
            .expect("a fixed-width integer field always fits its big-endian bytes");
    }
}

impl<T: Field + Copy + Default, const N: usize> Field for [T; N] {
    fn read(bytes: &[u8]) -> Option<Self> {
        let mut fields = [T::default(); N];
        for (i, field) in fields.iter_mut().enumerate() {
            *field = T::read(bytes.get(i * core::mem::size_of::<T>()..)?)?;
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

/// Collects the fields of a wire record into its fixed byte array (tests only).
#[cfg(test)]
pub(crate) struct Sink<'a> {
    pub(crate) bytes: &'a mut [u8],
    pub(crate) at: usize,
}

#[cfg(test)]
impl Extend<u8> for Sink<'_> {
    fn extend<T: IntoIterator<Item = u8>>(&mut self, iter: T) {
        for byte in iter {
            self.bytes[self.at] = byte;
            self.at += 1;
        }
    }
}

/// The four big-endian bytes of a `u32` (tests only).
#[cfg(test)]
pub(crate) fn be32(value: u32) -> [u8; 4] {
    let mut out = [0u8; 4];
    let mut sink = Sink {
        bytes: &mut out,
        at: 0,
    };
    BigEndian::<u32>::from(value)
        .write_to_extend(&mut sink)
        .expect("a u32 fits its four big-endian bytes");
    assert_eq!(sink.at, 4);
    out
}

/// Defines a fixed big-endian wire record: its native layout, the generated wire type,
/// and conversions between the record's bytes and its native fields.
macro_rules! record {
    ($(#[$meta:meta])* $name:ident, $wire:ident, $size:expr, { $($field:ident: $ty:tt),* $(,)? }) => {
        $(#[$meta])*
        #[derive(simple_endian::Endianize, Clone, Copy, Debug, PartialEq, Eq)]
        #[endian(be)]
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

            #[cfg(test)]
            fn bytes(self) -> [u8; $size] {
                let wire = $wire::from(self);
                let mut out = [0u8; $size];
                let mut sink = $crate::wire::Sink {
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
