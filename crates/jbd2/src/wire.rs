//! Byte-slice conversion for JBD2's big-endian on-disk records.
//!
//! Each record's native layout is defined once with `#[derive(Endianize)]` beside its
//! parser. `simple_endian` 0.4's `no_std` slice API reads and writes individual fields, so
//! this adapter assembles a generated `*Wire` type from a byte slice and serialises one
//! back without casts or allocation. Byte order and field conversion belong to `Endianize`.

use simple_endian::{BigEndian, FromSlice, SpecificEndian};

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

impl<T: SpecificEndian<T>> Field for BigEndian<T>
where
    Self: FromSlice,
{
    fn read(bytes: &[u8]) -> Option<Self> {
        Self::read_from_slice(bytes).ok()
    }

    fn write(&self, out: &mut impl Extend<u8>) {
        self.write_to_extend(out)
            .expect("a fixed-width integer field always fits its big-endian bytes");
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

/// Reads one big-endian `u32` from the start of `bytes`.
pub(crate) fn read_u32(bytes: &[u8]) -> Option<u32> {
    <BigEndian<u32>>::read_from_slice(bytes)
        .ok()
        .map(Into::into)
}

/// Writes one big-endian `u32` at the start of `out`.
pub(crate) fn write_u32(out: &mut [u8], value: u32) {
    let mut sink = Sink { bytes: out, at: 0 };
    BigEndian::from(value)
        .write_to_extend(&mut sink)
        .expect("a u32 always fits its big-endian bytes");
}

/// The big-endian bytes of one `u32`.
pub(crate) fn u32_bytes(value: u32) -> [u8; 4] {
    let mut out = [0; 4];
    write_u32(&mut out, value);
    out
}

/// Defines a fixed big-endian on-disk record: its native layout, the generated wire type,
/// and conversions between the record's bytes and its native fields.
///
/// The bracketed attribute list is applied to the `bytes` encoder; records that are only
/// written from tests pass `#[cfg(test)]` there so production builds do not carry an
/// unused method.
macro_rules! record {
    (
        $(#[$meta:meta])*
        $name:ident,
        $wire:ident,
        $size:expr,
        [$(#[$write:meta])*],
        { $($field:ident: $ty:tt),* $(,)? }
    ) => {
        $(#[$meta])*
        #[derive(simple_endian::Endianize, Clone, Copy, Debug, PartialEq, Eq)]
        #[endian(be)]
        #[repr(C)]
        pub(crate) struct $name {
            $(pub(crate) $field: $ty,)*
        }

        const _: () = {
            assert!(core::mem::size_of::<$wire>() == $size);
            assert!(core::mem::size_of::<$wire>() == 0 $(+ core::mem::size_of::<$ty>())*);
        };

        impl $name {
            /// The record's size in bytes.
            pub(crate) const LEN: usize = $size;

            /// Reads the record from the start of `bytes`, or `None` when it is too short.
            pub(crate) fn read(bytes: &[u8]) -> Option<Self> {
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

            /// The record's big-endian bytes.
            $(#[$write])*
            pub(crate) fn bytes(self) -> [u8; $size] {
                let wire = $wire::from(self);
                let mut out = [0u8; $size];
                let mut sink = $crate::wire::Sink { bytes: &mut out, at: 0 };
                $($crate::wire::Field::write(&wire.$field, &mut sink);)*
                let written = sink.at;
                assert!(written == $size);
                out
            }
        }
    };
}

pub(crate) use record;
