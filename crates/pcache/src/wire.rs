//! Fixed-endian page-cache protocol words: the 40-byte kernel.pcache queue
//! record and the RedoxFS pump's call tags.
//!
//! The record's native layout is defined once; Endianize supplies the wire type
//! and conversions. Its no_std slice API reads individual fields, so offsets come
//! from that generated type. Both directions avoid casts and allocation. The
//! pump's call tags are single fixed big-endian values, so they use
//! `BigEndian<u64>` over their exact byte spelling; the scheme's metadata words
//! themselves stay native-endian in the same-machine system-call ABI.

#[cfg(any(all(feature = "client", target_os = "redox"), test))]
use simple_endian::BigEndian;
use simple_endian::{Endianize, FromSlice};

/// The first metadata word of a call that forwards queue records to the file system's own
/// scheme (`client::spawn_pump`); the payload is the records' bytes. Its big-endian bytes
/// spell `"pcacherc"`, so it cannot be mistaken for a small verb of another protocol.
#[cfg(any(all(feature = "client", target_os = "redox"), test))]
pub const FORWARDED_RECORDS: BigEndian<u64> =
    BigEndian::from_bits(u64::from_ne_bytes(*b"pcacherc"));

/// The first metadata word of the call `client::spawn_flush_timer`'s thread makes on the
/// file system's own scheme: write back the objects past the age limit. It has no payload,
/// and its big-endian bytes spell `"pcachewb"`.
#[cfg(any(all(feature = "client", target_os = "redox"), test))]
pub const FLUSH_DUE: BigEndian<u64> = BigEndian::from_bits(u64::from_ne_bytes(*b"pcachewb"));

#[derive(Endianize, Clone, Copy, Debug, PartialEq, Eq)]
#[endian(le)]
#[repr(C)]
pub(crate) struct QueueRecord {
    pub(crate) kind: u16,
    pub(crate) count: u16,
    pub(crate) reserved: u32,
    pub(crate) object: u64,
    pub(crate) first: u64,
    pub(crate) generation: u64,
    pub(crate) fill: u64,
}

/// The queue record's wire size; checked against the published ABI below.
pub(crate) const BYTES: usize = size_of::<QueueRecordWire>();
const _: () = assert!(BYTES == 40);

impl QueueRecord {
    pub(crate) fn read(bytes: &[u8; BYTES]) -> Option<Self> {
        macro_rules! field {
            ($name:ident) => {
                FromSlice::read_from_slice(&bytes[core::mem::offset_of!(QueueRecordWire, $name)..])
                    .ok()?
            };
        }
        Some(
            QueueRecordWire {
                kind: field!(kind),
                count: field!(count),
                reserved: field!(reserved),
                object: field!(object),
                first: field!(first),
                generation: field!(generation),
                fill: field!(fill),
            }
            .into(),
        )
    }

    pub(crate) fn bytes(self) -> [u8; BYTES] {
        let wire = QueueRecordWire::from(self);
        let mut bytes = [0; BYTES];
        macro_rules! field {
            ($name:ident) => {
                put(
                    wire.$name,
                    &mut bytes[core::mem::offset_of!(QueueRecordWire, $name)..],
                );
            };
        }
        field!(kind);
        field!(count);
        field!(reserved);
        field!(object);
        field!(first);
        field!(generation);
        field!(fill);
        bytes
    }
}

/// Adapts a fixed record buffer to simple_endian's allocation-free writer.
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

fn put<T: FromSlice>(field: T, bytes: &mut [u8]) {
    field
        .write_to_extend(&mut Sink { bytes, written: 0 })
        .expect("queue fields are supported integer widths, within the fixed wire layout");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn queue_record_has_exact_little_endian_bytes() {
        let record = QueueRecord {
            kind: 0x0102,
            count: 0x0304,
            reserved: 0x0a0b_0c0d,
            object: 0x1122_3344_5566_7788,
            first: 0x0102_0304_0506_0708,
            generation: 0xdead_beef_cafe_babe,
            fill: 0x0123_4567_89ab_cdef,
        };
        let fixture = [
            0x02, 0x01, 0x04, 0x03, 0x0d, 0x0c, 0x0b, 0x0a, 0x88, 0x77, 0x66, 0x55, 0x44, 0x33,
            0x22, 0x11, 0x08, 0x07, 0x06, 0x05, 0x04, 0x03, 0x02, 0x01, 0xbe, 0xba, 0xfe, 0xca,
            0xef, 0xbe, 0xad, 0xde, 0xef, 0xcd, 0xab, 0x89, 0x67, 0x45, 0x23, 0x01,
        ];
        assert_eq!(record.bytes(), fixture);
        assert_eq!(QueueRecord::read(&fixture), Some(record));
    }

    #[test]
    fn call_tags_keep_their_big_endian_bytes() {
        for (tag, bytes, native) in [
            (FORWARDED_RECORDS, *b"pcacherc", 0x7063_6163_6865_7263_u64),
            (FLUSH_DUE, *b"pcachewb", 0x7063_6163_6865_7762_u64),
        ] {
            assert_eq!(tag.to_bits().to_ne_bytes(), bytes);
            assert_eq!(tag.to_native(), native);
        }
    }
}
