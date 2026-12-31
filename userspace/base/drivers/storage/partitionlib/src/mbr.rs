//! Master Boot Record parsing.
//!
//! An MBR sector is 512 bytes: a 446-byte bootstrap area, four 16-byte
//! partition entries and the 0xAA55 signature. Each entry's fields are
//! little-endian on disk and are modeled once as a `simple_endian`
//! `#[derive(Endianize)]` record; the generated wire type pins the layout and
//! the slice codec decodes it at the sector boundary.

use std::io::{self, Read, Seek};
use std::mem::{offset_of, size_of};

use simple_endian::{Endianize, FromSlice, LittleEndian};

const HEADER_LEN: usize = 512;
const BOOTSTRAP_LEN: usize = 446;
const ENTRY_LEN: usize = 16;
const ENTRY_COUNT: usize = 4;
const ENTRY_OFFSET: usize = 446;
const SIGNATURE_OFFSET: usize = 510;
const SIGNATURE: u16 = 0xAA55;

/// A 16-byte MBR partition entry.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Endianize)]
#[endian(le)]
#[wire_repr(C, packed)]
#[wire_derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(C)]
pub(crate) struct Entry {
    pub(crate) drive_attrs: u8,
    pub(crate) start_head: u8,
    pub(crate) start_cs: u16,
    pub(crate) sys_id: u8,
    pub(crate) end_head: u8,
    pub(crate) end_cs: u16,
    pub(crate) rel_sector: u32,
    pub(crate) len: u32,
}

const _: () = {
    assert!(size_of::<EntryWire>() == ENTRY_LEN);
    assert!(offset_of!(EntryWire, drive_attrs) == 0);
    assert!(offset_of!(EntryWire, start_head) == 1);
    assert!(offset_of!(EntryWire, start_cs) == 2);
    assert!(offset_of!(EntryWire, sys_id) == 4);
    assert!(offset_of!(EntryWire, end_head) == 5);
    assert!(offset_of!(EntryWire, end_cs) == 6);
    assert!(offset_of!(EntryWire, rel_sector) == 8);
    assert!(offset_of!(EntryWire, len) == 12);
    assert!(ENTRY_OFFSET + ENTRY_COUNT * ENTRY_LEN == SIGNATURE_OFFSET);
    assert!(SIGNATURE_OFFSET + size_of::<LittleEndian<u16>>() == HEADER_LEN);
};

impl Entry {
    /// Decodes one entry from its 16 on-disk little-endian bytes.
    fn from_bytes(bytes: &[u8]) -> Self {
        let wire = EntryWire {
            drive_attrs: read_field(bytes, offset_of!(EntryWire, drive_attrs)),
            start_head: read_field(bytes, offset_of!(EntryWire, start_head)),
            start_cs: read_field(bytes, offset_of!(EntryWire, start_cs)),
            sys_id: read_field(bytes, offset_of!(EntryWire, sys_id)),
            end_head: read_field(bytes, offset_of!(EntryWire, end_head)),
            end_cs: read_field(bytes, offset_of!(EntryWire, end_cs)),
            rel_sector: read_field(bytes, offset_of!(EntryWire, rel_sector)),
            len: read_field(bytes, offset_of!(EntryWire, len)),
        };
        Self::from(wire)
    }
}

/// The 512-byte MBR sector.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Header {
    pub(crate) bootstrap: [u8; BOOTSTRAP_LEN],
    pub(crate) first_entry: Entry,
    pub(crate) second_entry: Entry,
    pub(crate) third_entry: Entry,
    pub(crate) fourth_entry: Entry,
    pub(crate) last_signature: u16, // 0xAA55
}

impl Header {
    /// Decodes an MBR sector from its 512 on-disk bytes.
    fn from_bytes(bytes: &[u8; HEADER_LEN]) -> Self {
        let entry = |index: usize| {
            let at = ENTRY_OFFSET + index * ENTRY_LEN;
            Entry::from_bytes(&bytes[at..at + ENTRY_LEN])
        };
        let mut bootstrap = [0; BOOTSTRAP_LEN];
        bootstrap.copy_from_slice(&bytes[..BOOTSTRAP_LEN]);
        Self {
            bootstrap,
            first_entry: entry(0),
            second_entry: entry(1),
            third_entry: entry(2),
            fourth_entry: entry(3),
            last_signature: read_field::<LittleEndian<u16>>(bytes, SIGNATURE_OFFSET).to_native(),
        }
    }

    pub(crate) fn partitions(&self) -> impl Iterator<Item = Entry> {
        [
            self.first_entry,
            self.second_entry,
            self.third_entry,
            self.fourth_entry,
        ]
        .into_iter()
        .filter(Entry::is_valid)
    }
}

impl Entry {
    fn is_valid(&self) -> bool {
        (self.drive_attrs == 0 || self.drive_attrs == 0x80) && self.len != 0
    }
}

pub(crate) fn read_header<D: Read + Seek>(device: &mut D) -> io::Result<Option<Header>> {
    device.seek(io::SeekFrom::Start(0))?;

    let mut bytes = [0u8; HEADER_LEN];
    device.read_exact(&mut bytes)?;

    let header = Header::from_bytes(&bytes);

    if header.last_signature != SIGNATURE {
        return Ok(None);
    }

    Ok(Some(header))
}

/// Reads one little-endian wire field at `offset` in `bytes`.
fn read_field<T: FromSlice>(bytes: &[u8], offset: usize) -> T {
    T::read_from_slice(
        bytes
            .get(offset..)
            .expect("a wire field starts inside its fixed-size record"),
    )
    .expect("a wire field fits its fixed-size record")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A literal MBR sector: bootstrap marker bytes, four entries (one bootable,
    /// one with an invalid drive attribute, one with zero length, one data
    /// partition) and the 0xAA55 signature.
    #[rustfmt::skip]
    const MBR: [u8; HEADER_LEN] = [
        0xfa, 0x33, 0xc0, 0x8e, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // 0x000
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // 0x010
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // 0x020
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // 0x030
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // 0x040
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // 0x050
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // 0x060
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // 0x070
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // 0x080
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // 0x090
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // 0x0A0
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // 0x0B0
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // 0x0C0
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // 0x0D0
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // 0x0E0
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // 0x0F0
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // 0x100
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // 0x110
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // 0x120
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // 0x130
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // 0x140
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // 0x150
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // 0x160
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // 0x170
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // 0x180
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // 0x190
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // 0x1A0
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xde, 0xad, 0xbe, 0xef, 0x80, 0x01, // 0x1B0
        0x03, 0x02, 0x83, 0x04, 0x06, 0x05, 0x44, 0x33, 0x22, 0x11, 0x88, 0x77, 0x66, 0x55, 0x01, 0x11, // 0x1C0
        0x13, 0x12, 0x07, 0x14, 0x16, 0x15, 0x24, 0x23, 0x22, 0x21, 0x28, 0x27, 0x26, 0x25, 0x00, 0x21, // 0x1D0
        0x23, 0x22, 0x0b, 0x24, 0x26, 0x25, 0x34, 0x33, 0x32, 0x31, 0x00, 0x00, 0x00, 0x00, 0x00, 0x31, // 0x1E0
        0x33, 0x32, 0x82, 0x34, 0x36, 0x35, 0x44, 0x43, 0x42, 0x41, 0x48, 0x47, 0x46, 0x45, 0x55, 0xaa, // 0x1F0
    ];

    #[test]
    fn header_decodes_literal_mbr_bytes() {
        let header = Header::from_bytes(&MBR);
        assert_eq!(header.bootstrap, MBR[..BOOTSTRAP_LEN]);
        assert_eq!(
            header.first_entry,
            Entry {
                drive_attrs: 0x80,
                start_head: 0x01,
                start_cs: 0x0203,
                sys_id: 0x83,
                end_head: 0x04,
                end_cs: 0x0506,
                rel_sector: 0x1122_3344,
                len: 0x5566_7788,
            }
        );
        assert_eq!(
            header.second_entry,
            Entry {
                drive_attrs: 0x01,
                start_head: 0x11,
                start_cs: 0x1213,
                sys_id: 0x07,
                end_head: 0x14,
                end_cs: 0x1516,
                rel_sector: 0x2122_2324,
                len: 0x2526_2728,
            }
        );
        assert_eq!(
            header.third_entry,
            Entry {
                drive_attrs: 0x00,
                start_head: 0x21,
                start_cs: 0x2223,
                sys_id: 0x0b,
                end_head: 0x24,
                end_cs: 0x2526,
                rel_sector: 0x3132_3334,
                len: 0,
            }
        );
        assert_eq!(
            header.fourth_entry,
            Entry {
                drive_attrs: 0x00,
                start_head: 0x31,
                start_cs: 0x3233,
                sys_id: 0x82,
                end_head: 0x34,
                end_cs: 0x3536,
                rel_sector: 0x4142_4344,
                len: 0x4546_4748,
            }
        );
        assert_eq!(header.last_signature, SIGNATURE);
    }

    #[test]
    fn partitions_skips_invalid_entries() {
        let header = Header::from_bytes(&MBR);
        let entries: Vec<_> = header.partitions().collect();
        assert_eq!(entries, [header.first_entry, header.fourth_entry]);
    }

    #[test]
    fn entries_encode_to_literal_mbr_bytes() {
        let header = Header::from_bytes(&MBR);
        let mut encoded = [0u8; HEADER_LEN];
        encoded[..BOOTSTRAP_LEN].copy_from_slice(&header.bootstrap);
        let entries = [
            header.first_entry,
            header.second_entry,
            header.third_entry,
            header.fourth_entry,
        ];
        for (index, entry) in entries.into_iter().enumerate() {
            let wire = EntryWire::from(entry);
            let out = &mut encoded[ENTRY_OFFSET + index * ENTRY_LEN..];
            put_field(out, offset_of!(EntryWire, drive_attrs), wire.drive_attrs);
            put_field(out, offset_of!(EntryWire, start_head), wire.start_head);
            put_field(out, offset_of!(EntryWire, start_cs), wire.start_cs);
            put_field(out, offset_of!(EntryWire, sys_id), wire.sys_id);
            put_field(out, offset_of!(EntryWire, end_head), wire.end_head);
            put_field(out, offset_of!(EntryWire, end_cs), wire.end_cs);
            put_field(out, offset_of!(EntryWire, rel_sector), wire.rel_sector);
            put_field(out, offset_of!(EntryWire, len), wire.len);
        }
        put_field(
            &mut encoded,
            SIGNATURE_OFFSET,
            LittleEndian::from(header.last_signature),
        );
        assert_eq!(encoded, MBR);
    }

    #[test]
    fn read_header_rejects_wrong_signature() {
        let mut raw = MBR;
        raw[SIGNATURE_OFFSET..].copy_from_slice(&[0, 0]);
        let mut cursor = io::Cursor::new(raw);
        assert_eq!(read_header(&mut cursor).unwrap(), None);
    }

    /// Writes one endian-wrapped field at `offset` in `bytes`.
    fn put_field<T: FromSlice>(bytes: &mut [u8], offset: usize, value: T) {
        let mut sink = SliceSink {
            bytes: &mut bytes[offset..],
            written: 0,
        };
        value
            .write_to_extend(&mut sink)
            .expect("a wire field fits its fixed-size record");
        assert_eq!(sink.written, size_of::<T>());
    }

    /// Collects a wire field's bytes into a fixed record.
    struct SliceSink<'a> {
        bytes: &'a mut [u8],
        written: usize,
    }

    impl Extend<u8> for SliceSink<'_> {
        fn extend<T: IntoIterator<Item = u8>>(&mut self, iter: T) {
            for byte in iter {
                self.bytes[self.written] = byte;
                self.written += 1;
            }
        }
    }
}
