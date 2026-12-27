//! Byte-slice conversion for JBD2's big-endian on-disk records.
//!
//! Each record has a native struct with plain integer fields and a `*Wire` twin whose
//! fields are `simple_endian::BigEndian<T>` (or raw bytes, where the format has bytes).
//! `simple_endian` 0.4's `no_std` slice API reads and writes individual fields, so this
//! adapter assembles a wire type from a byte slice and serialises one back without casts or
//! allocation. Byte order and field conversion belong to `BigEndian`.
//!
//! The pairs are declared with [`record!`] rather than `#[derive(Endianize)]` because
//! ext4d enables `simple_endian`'s `io-std` feature in the same build graph, which makes the
//! derive expand `::std::io` implementations inside this `no_std` crate.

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

/// Converts a native field to and from its on-disk representation.
pub(crate) trait ToWire: Copy {
    /// The field's on-disk type.
    type Wire;

    /// Wraps the native value in its endian wrapper.
    fn to_wire(self) -> Self::Wire;

    /// Unwraps the on-disk value to its native integer or bytes.
    fn from_wire(wire: Self::Wire) -> Self;
}

impl ToWire for u8 {
    type Wire = u8;

    fn to_wire(self) -> Self::Wire {
        self
    }

    fn from_wire(wire: Self::Wire) -> Self {
        wire
    }
}

impl ToWire for u32 {
    type Wire = BigEndian<u32>;

    fn to_wire(self) -> Self::Wire {
        BigEndian::from(self)
    }

    fn from_wire(wire: Self::Wire) -> Self {
        wire.to_native()
    }
}

impl ToWire for u64 {
    type Wire = BigEndian<u64>;

    fn to_wire(self) -> Self::Wire {
        BigEndian::from(self)
    }

    fn from_wire(wire: Self::Wire) -> Self {
        wire.to_native()
    }
}

impl<const N: usize> ToWire for [u8; N] {
    type Wire = [u8; N];

    fn to_wire(self) -> Self::Wire {
        self
    }

    fn from_wire(wire: Self::Wire) -> Self {
        wire
    }
}

impl<const N: usize> ToWire for [u32; N] {
    type Wire = [BigEndian<u32>; N];

    fn to_wire(self) -> Self::Wire {
        self.map(BigEndian::from)
    }

    fn from_wire(wire: Self::Wire) -> Self {
        wire.map(|value| value.to_native())
    }
}

/// Defines a fixed big-endian on-disk record: its native layout, the wire type whose
/// fields are `BigEndian` wrappers or raw bytes, and conversions between the record's
/// bytes and its native fields.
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
        { $($field:ident: $native:ty = $wire_ty:ty),* $(,)? }
    ) => {
        $(#[$meta])*
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        #[repr(C)]
        pub(crate) struct $name {
            $(pub(crate) $field: $native,)*
        }

        /// The record's big-endian wire layout.
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        #[repr(C)]
        pub(crate) struct $wire {
            $(pub(crate) $field: $wire_ty,)*
        }

        impl From<$name> for $wire {
            fn from(v: $name) -> Self {
                Self {
                    $($field: $crate::wire::ToWire::to_wire(v.$field),)*
                }
            }
        }

        impl From<$wire> for $name {
            fn from(v: $wire) -> Self {
                Self {
                    $($field: $crate::wire::ToWire::from_wire(v.$field),)*
                }
            }
        }

        const _: () = {
            assert!(core::mem::size_of::<$wire>() == $size);
            assert!(core::mem::size_of::<$wire>() == 0 $(+ core::mem::size_of::<$native>())*);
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
