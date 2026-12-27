//! Little-endian byte-slice codec for Linux ABI wire records.
//!
//! Each record's native layout is defined once with `#[derive(simple_endian::Endianize)]`
//! and `#[endian(le)]` beside its parser. `simple_endian` 0.4's allocation-free `no_std`
//! slice API reads and writes individual fields, so this adapter assembles a generated
//! `*Wire` type from a byte slice and serialises one back without casts or allocation.
//! Byte order and field widths belong to the derive.

use core::mem::size_of;

use simple_endian::{FromSlice, LittleEndian};

/// A field of a wire record: raw bytes or an endian-wrapped integer.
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
            let Some(slot) = self.bytes.get_mut(self.at) else {
                return;
            };
            *slot = byte;
            self.at = self.at.saturating_add(1);
        }
    }
}

/// Defines a fixed little-endian wire record: its native layout, the generated wire type,
/// and conversions between the record's bytes and its native fields.
///
/// The `write` form keeps the encoder available outside unit tests for records that
/// serialize in production; without it, `bytes` exists only under `cfg(test)` for
/// fixture builders.
macro_rules! record {
    (
        $(#[$meta:meta])*
        $name:ident, $wire:ident, $size:expr,
        write,
        { $($field:ident: $ty:tt),* $(,)? }
    ) => {
        $crate::wire::record!(
            @layout
            $(#[$meta])*
            $name, $wire, $size, all,
            { $($field: $ty),* }
        );
    };
    (
        $(#[$meta:meta])*
        $name:ident, $wire:ident, $size:expr,
        { $($field:ident: $ty:tt),* $(,)? }
    ) => {
        $crate::wire::record!(
            @layout
            $(#[$meta])*
            $name, $wire, $size, test,
            { $($field: $ty),* }
        );
    };
    (
        @layout
        $(#[$meta:meta])*
        $name:ident, $wire:ident, $size:expr, $write:ident,
        { $($field:ident: $ty:tt),* $(,)? }
    ) => {
        $(#[$meta])*
        #[derive(simple_endian::Endianize, Clone, Copy, Debug, PartialEq, Eq)]
        #[endian(le)]
        struct $name {
            $($field: $ty,)*
        }

        const _: () = {
            assert!(core::mem::size_of::<$wire>() == $size);
            let summed = 0usize $(.saturating_add(core::mem::size_of::<$ty>()))*;
            assert!(core::mem::size_of::<$wire>() == summed);
        };

        impl $name {
            /// Reads the record from the start of `bytes`, or `None` when it is too short.
            fn read(bytes: &[u8]) -> Option<Self> {
                let bytes = bytes.get(..core::mem::size_of::<$wire>())?;
                Some(
                    $wire {
                        $($field: $crate::wire::Field::read(
                            bytes.get(core::mem::offset_of!($wire, $field)..)?
                        )?,)*
                    }
                    .into(),
                )
            }

            $crate::wire::record!(@bytes $write, $wire, $size, { $($field),* });
        }
    };
    (@bytes test, $wire:ident, $size:expr, { $($field:ident),* $(,)? }) => {
        /// The record's little-endian wire bytes.
        #[cfg(test)]
        fn bytes(self) -> [u8; $size] {
            let wire = $wire::from(self);
            let mut out = [0u8; $size];
            let mut sink = $crate::wire::SliceSink {
                bytes: &mut out,
                at: 0,
            };
            $(
                let value = wire.$field;
                $crate::wire::Field::write(&value, &mut sink);
            )*
            assert_eq!(sink.at, $size, "a record writes its whole fixed width");
            out
        }
    };
    (@bytes all, $wire:ident, $size:expr, { $($field:ident),* $(,)? }) => {
        /// The record's little-endian wire bytes.
        fn bytes(self) -> [u8; $size] {
            let wire = $wire::from(self);
            let mut out = [0u8; $size];
            let mut sink = $crate::wire::SliceSink {
                bytes: &mut out,
                at: 0,
            };
            $(
                let value = wire.$field;
                $crate::wire::Field::write(&value, &mut sink);
            )*
            assert_eq!(sink.at, $size, "a record writes its whole fixed width");
            out
        }
    };
}

pub(crate) use record;
