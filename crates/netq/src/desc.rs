//! The entries of the four rings.
//!
//! | Ring | Producer → consumer | Entry | Type |
//! | --- | --- | --- | --- |
//! | Fill | application → driver | [`FRAME_ENTRY_BYTES`]: frame offset | [`Frame`] |
//! | RX | driver → application | [`PACKET_ENTRY_BYTES`]: offset, length, flags | [`Packet`] |
//! | TX | application → driver | [`PACKET_ENTRY_BYTES`]: offset, length, flags | [`Packet`] |
//! | Completion | driver → application | [`FRAME_ENTRY_BYTES`]: frame offset | [`Frame`] |
//!
//! A frame entry is the wire form of a `simple_endian` record with one little-endian `u64`
//! field. A packet descriptor is the wire form of a `simple_endian` record with a little-endian
//! offset (`u64`), packet length in bytes (`u32`) and flags (`u32`, all reserved and zero in
//! this version).
//!
//! The consumer copies a whole entry out of shared memory first and decodes the copy, so the
//! producer cannot change it between the check and the use. Decoding checks the entry against
//! the consumer's own [`Umem`]: a driver drops and counts an entry that fails, so a hostile
//! application can never make the device reach outside its UMEM.

use core::mem::{offset_of, size_of};

use simple_endian::{Endianize, FromSlice};
use thiserror::Error;

use crate::umem::{Frame, FrameError, Umem};

/// The size of a Fill or Completion ring entry.
pub const FRAME_ENTRY_BYTES: usize = 8;

/// The size of an RX or TX ring entry.
pub const PACKET_ENTRY_BYTES: usize = 16;

/// A Fill or Completion ring entry: one little-endian frame offset.
#[derive(Endianize, Clone, Copy, Debug, PartialEq, Eq)]
#[endian(le)]
#[repr(C)]
struct FrameEntry {
    offset: u64,
}

/// An RX or TX ring entry: little-endian offset, length and flags.
#[derive(Endianize, Clone, Copy, Debug, PartialEq, Eq)]
#[endian(le)]
#[repr(C)]
struct PacketDescriptor {
    offset: u64,
    length: u32,
    flags: u32,
}

const _: () = {
    assert!(size_of::<FrameEntryWire>() == FRAME_ENTRY_BYTES);
    assert!(size_of::<PacketDescriptorWire>() == PACKET_ENTRY_BYTES);
    assert!(
        size_of::<PacketDescriptorWire>() == size_of::<u64>() + size_of::<u32>() + size_of::<u32>()
    );
};

impl FrameEntry {
    /// Reads the entry from its fixed wire bytes.
    fn read(entry: [u8; FRAME_ENTRY_BYTES]) -> Self {
        let wire = FrameEntryWire {
            offset: field(&entry, offset_of!(FrameEntryWire, offset)),
        };
        Self::from(wire)
    }

    /// The entry's fixed little-endian wire bytes.
    fn write(self) -> [u8; FRAME_ENTRY_BYTES] {
        let wire = FrameEntryWire::from(self);
        let mut entry = [0; FRAME_ENTRY_BYTES];
        put(&mut entry, offset_of!(FrameEntryWire, offset), wire.offset);
        entry
    }
}

impl PacketDescriptor {
    /// Reads the descriptor from its fixed wire bytes.
    fn read(entry: [u8; PACKET_ENTRY_BYTES]) -> Self {
        let wire = PacketDescriptorWire {
            offset: field(&entry, offset_of!(PacketDescriptorWire, offset)),
            length: field(&entry, offset_of!(PacketDescriptorWire, length)),
            flags: field(&entry, offset_of!(PacketDescriptorWire, flags)),
        };
        Self::from(wire)
    }

    /// The descriptor's fixed little-endian wire bytes.
    fn write(self) -> [u8; PACKET_ENTRY_BYTES] {
        let wire = PacketDescriptorWire::from(self);
        let mut entry = [0; PACKET_ENTRY_BYTES];
        put(
            &mut entry,
            offset_of!(PacketDescriptorWire, offset),
            wire.offset,
        );
        put(
            &mut entry,
            offset_of!(PacketDescriptorWire, length),
            wire.length,
        );
        put(
            &mut entry,
            offset_of!(PacketDescriptorWire, flags),
            wire.flags,
        );
        entry
    }
}

/// Reads one endian-wrapped field from its offset in a fixed record.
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

/// A Fill or Completion entry for `frame`.
pub fn encode_frame(frame: Frame) -> [u8; FRAME_ENTRY_BYTES] {
    FrameEntry {
        offset: frame.offset(),
    }
    .write()
}

/// The frame a Fill or Completion entry names.
///
/// # Errors
///
/// [`FrameError`] when the offset is not one of `umem`'s frames.
pub fn decode_frame(entry: [u8; FRAME_ENTRY_BYTES], umem: &Umem) -> Result<Frame, FrameError> {
    umem.frame_at(FrameEntry::read(entry).offset)
}

/// A packet in one frame: an RX or TX entry.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Packet {
    frame: Frame,
    len: u32,
}

impl Packet {
    /// A packet of `len` bytes at the start of `frame`.
    ///
    /// # Errors
    ///
    /// [`DescError::Frame`] when `frame` is not one of `umem`'s, and [`DescError::Length`] when
    /// `len` is 0 or larger than a frame.
    pub const fn new(umem: &Umem, frame: Frame, len: u32) -> Result<Self, DescError> {
        if let Err(error) = umem.frame_at(frame.offset()) {
            return Err(DescError::Frame(error));
        }
        if len == 0 || len > umem.frame_size().bytes() {
            return Err(DescError::Length { len });
        }
        Ok(Self { frame, len })
    }

    /// The frame that holds the packet.
    pub const fn frame(&self) -> Frame {
        self.frame
    }

    /// The packet's length in bytes.
    pub const fn len(&self) -> u32 {
        self.len
    }

    /// Whether the packet is empty; never, since [`Packet::new`] refuses that.
    pub const fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// The ring entry.
    pub fn to_bytes(&self) -> [u8; PACKET_ENTRY_BYTES] {
        PacketDescriptor {
            offset: self.frame.offset(),
            length: self.len,
            flags: 0,
        }
        .write()
    }

    /// The packet a ring entry describes.
    ///
    /// # Errors
    ///
    /// [`DescError::Frame`] when the offset is not one of `umem`'s frames,
    /// [`DescError::Length`] when the length is 0 or larger than a frame, and
    /// [`DescError::Flags`] when a reserved flag is set.
    pub fn from_bytes(entry: [u8; PACKET_ENTRY_BYTES], umem: &Umem) -> Result<Self, DescError> {
        let descriptor = PacketDescriptor::read(entry);
        if descriptor.flags != 0 {
            return Err(DescError::Flags {
                flags: descriptor.flags,
            });
        }
        let frame = umem.frame_at(descriptor.offset)?;
        Self::new(umem, frame, descriptor.length)
    }
}

/// Why a packet descriptor was refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Error)]
#[non_exhaustive]
pub enum DescError {
    /// The offset is not a frame of the UMEM.
    #[error("the packet's frame is not in the UMEM")]
    Frame(#[from] FrameError),
    /// The length is 0 or larger than a frame.
    #[error("a packet of {len} bytes does not fit a UMEM frame")]
    Length {
        /// The length.
        len: u32,
    },
    /// A reserved flag is set.
    #[error("reserved packet flags {flags:#x} are set")]
    Flags {
        /// The flags word.
        flags: u32,
    },
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::umem::FrameSize;

    fn umem() -> Umem {
        Umem::new(16 * 2048, FrameSize::Bytes2048).expect("a valid UMEM")
    }

    #[test]
    fn frame_entries_round_trip_and_are_checked() {
        let umem = umem();
        for frame in umem.iter() {
            assert_eq!(decode_frame(encode_frame(frame), &umem), Ok(frame));
        }
        assert_eq!(
            decode_frame(FrameEntry { offset: 100 }.write(), &umem),
            Err(FrameError::Unaligned { offset: 100 })
        );
        let past = 16 * 2048u64;
        assert_eq!(
            decode_frame(FrameEntry { offset: past }.write(), &umem),
            Err(FrameError::OutOfRange { offset: past })
        );
    }

    #[test]
    fn packets_round_trip_and_are_checked() {
        let umem = umem();
        let frame = umem.frame(5).expect("frame 5");
        let packet = Packet::new(&umem, frame, 2048).expect("a full frame");
        assert_eq!(Packet::from_bytes(packet.to_bytes(), &umem), Ok(packet));
        assert_eq!(packet.len(), 2048);
        assert!(!packet.is_empty());
        assert_eq!(
            Packet::new(&umem, frame, 0),
            Err(DescError::Length { len: 0 })
        );
        assert_eq!(
            Packet::new(&umem, frame, 2049),
            Err(DescError::Length { len: 2049 })
        );

        let flagged = PacketDescriptor {
            offset: frame.offset(),
            length: packet.len(),
            flags: 0x8000_0000,
        }
        .write();
        assert_eq!(
            Packet::from_bytes(flagged, &umem),
            Err(DescError::Flags { flags: 0x8000_0000 })
        );
        let outside = PacketDescriptor {
            offset: 64 * 2048,
            length: packet.len(),
            flags: 0,
        }
        .write();
        assert!(matches!(
            Packet::from_bytes(outside, &umem),
            Err(DescError::Frame(FrameError::OutOfRange { .. }))
        ));
        // A frame of a larger UMEM is not one of this UMEM's.
        let larger = Umem::new(64 * 2048, FrameSize::Bytes2048).expect("a valid UMEM");
        let foreign = larger.frame(40).expect("frame 40");
        assert!(matches!(
            Packet::new(&umem, foreign, 64),
            Err(DescError::Frame(_))
        ));
    }

    /// Whatever bytes a hostile peer writes, decoding never panics, and an entry it accepts
    /// names a frame inside the UMEM and a length that fits.
    #[test]
    fn hostile_entries_are_contained() {
        let umem = umem();
        let mut seed: u64 = 0x0123_4567_89ab_cdef;
        let mut next = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        for round in 0..100_000u64 {
            let mut entry = [0u8; PACKET_ENTRY_BYTES];
            for byte in &mut entry {
                *byte = next() as u8;
            }
            // Bias some entries towards plausible values so the accepting path runs too.
            if round % 2 == 0 {
                entry = PacketDescriptor {
                    offset: (next() % 20) * 2048,
                    length: (next() % 2100) as u32,
                    flags: 0,
                }
                .write();
            }
            if let Ok(packet) = Packet::from_bytes(entry, &umem) {
                assert!(packet.frame().offset() + u64::from(packet.len()) <= umem.bytes());
                assert_eq!(packet.to_bytes(), entry);
            }
            let frame_entry: [u8; 8] = entry[..8].try_into().expect("8 bytes");
            if let Ok(frame) = decode_frame(frame_entry, &umem) {
                assert!(frame.offset() < umem.bytes());
            }
        }
    }
}
