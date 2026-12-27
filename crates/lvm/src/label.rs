//! The physical-volume label: the label header and PV header in one 512-byte sector among the
//! first four of the device (libvslvm "Logical Volume Manager (LVM) format", section 2; pvck(8)).
//!
//! The label header is `LABELONE`, the sector's own number, a checksum of bytes 20..512, the
//! offset of the PV header, and the type `LVM2 001`. The PV header holds the PV UUID, the device
//! size, and two zero-terminated lists of (offset, size) areas: data areas, then metadata areas.
//! All integers are little-endian.

use alloc::vec::Vec;
use core::fmt;
use core::mem::size_of;

use thiserror::Error;

use crate::crc;
use crate::wire::record;

/// The sector size LVM addresses in.
pub const SECTOR: usize = 512;
/// How many sectors from the start of the device may hold the label.
pub const LABEL_SECTORS: usize = 4;
/// The label header's identifier.
pub const LABEL_ID: [u8; 8] = *b"LABELONE";
/// The label type of LVM2 physical volumes.
pub const LABEL_TYPE: [u8; 8] = *b"LVM2 001";
/// The length of a PV or VG UUID without dashes.
pub const UUID_LEN: usize = 32;

record!(
    /// The 32-byte label header at the start of a label sector.
    LabelHeader,
    LabelHeaderWire,
    32,
    {
        id: [u8; 8],
        sector: u64,
        checksum: u32,
        pv_header_offset: u32,
        label_type: [u8; 8],
    }
);

record!(
    /// The fixed start of a PV header: the PV UUID and the recorded device size.
    PvHeader,
    PvHeaderWire,
    UUID_LEN + 8,
    {
        uuid: [u8; UUID_LEN],
        device_size: u64,
    }
);

record!(
    /// One (offset, size) entry in a zero-terminated PV header area list.
    AreaEntry,
    AreaEntryWire,
    16,
    {
        offset: u64,
        size: u64,
    }
);

/// A PV, VG or LV UUID: 32 characters, written in metadata with dashes as 6-4-4-4-4-4-6.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Uuid([u8; UUID_LEN]);

/// Where the dashes go in the written form.
const GROUPS: [usize; 7] = [6, 4, 4, 4, 4, 4, 6];

impl Uuid {
    /// A UUID from its 32 undashed characters, which must be ASCII letters and digits.
    pub fn from_raw(raw: [u8; UUID_LEN]) -> Option<Self> {
        raw.iter()
            .all(u8::is_ascii_alphanumeric)
            .then_some(Self(raw))
    }

    /// A UUID from its dashed form, as metadata writes it.
    pub fn parse(text: &str) -> Option<Self> {
        let mut raw = [0u8; UUID_LEN];
        let mut groups = text.split('-');
        let mut at = 0;
        for len in GROUPS {
            let group = groups.next()?;
            if group.len() != len {
                return None;
            }
            raw[at..at + len].copy_from_slice(group.as_bytes());
            at += len;
        }
        if groups.next().is_some() {
            return None;
        }
        Self::from_raw(raw)
    }

    /// The 32 undashed characters.
    pub fn as_bytes(&self) -> &[u8; UUID_LEN] {
        &self.0
    }
}

impl fmt::Display for Uuid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut at = 0;
        for (i, len) in GROUPS.into_iter().enumerate() {
            if i > 0 {
                f.write_str("-")?;
            }
            for &b in &self.0[at..at + len] {
                write!(f, "{}", char::from(b))?;
            }
            at += len;
        }
        Ok(())
    }
}

impl fmt::Debug for Uuid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Uuid({self})")
    }
}

/// A byte range of the device.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Area {
    /// The offset from the start of the device, in bytes.
    pub offset: u64,
    /// The size in bytes; 0 for a data area means "to the end of the device".
    pub size: u64,
}

/// A parsed PV label.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PvLabel {
    /// Which of the first four sectors held it.
    pub sector: u8,
    /// The PV UUID.
    pub pv_uuid: Uuid,
    /// The device size recorded at `pvcreate`, in bytes.
    pub device_size: u64,
    /// The data areas (normally one, starting at the first extent).
    pub data_areas: Vec<Area>,
    /// The metadata areas (zero, one at the start, or two with one at the end).
    pub metadata_areas: Vec<Area>,
}

impl PvLabel {
    /// Finds and parses the label in the first [`LABEL_SECTORS`] sectors of the device.
    ///
    /// # Errors
    ///
    /// [`LabelError::NotFound`] when no sector starts with `LABELONE`, or the error of the
    /// first sector that does but is not a valid label.
    pub fn find(start: &[u8; SECTOR * LABEL_SECTORS]) -> Result<Self, LabelError> {
        let mut first_error = None;
        for (index, sector) in start.chunks_exact(SECTOR).enumerate() {
            if sector[..8] != LABEL_ID {
                continue;
            }
            match Self::parse(sector.try_into().expect("512-byte chunk"), index as u8) {
                Ok(label) => return Ok(label),
                Err(error) => {
                    first_error.get_or_insert(error);
                }
            }
        }
        Err(first_error.unwrap_or(LabelError::NotFound))
    }

    /// Parses the label in `sector`, which is sector `index` of the device.
    ///
    /// # Errors
    ///
    /// A [`LabelError`] naming the first field that is not valid.
    pub fn parse(sector: &[u8; SECTOR], index: u8) -> Result<Self, LabelError> {
        let header = LabelHeader::read(sector).expect("a 512-byte sector holds the label header");
        if header.id != LABEL_ID {
            return Err(LabelError::NotFound);
        }
        if header.sector != u64::from(index) {
            return Err(LabelError::SectorNumber {
                recorded: header.sector,
            });
        }
        if header.checksum != crc::checksum(&sector[20..]) {
            return Err(LabelError::Checksum);
        }
        if header.label_type != LABEL_TYPE {
            return Err(LabelError::Type);
        }
        let pv_at = header.pv_header_offset as usize;
        // The PV header needs its UUID, size and two list terminators at least.
        if pv_at < size_of::<LabelHeaderWire>()
            || pv_at + size_of::<PvHeaderWire>() + 2 * size_of::<AreaEntryWire>() > SECTOR
        {
            return Err(LabelError::HeaderOffset(header.pv_header_offset));
        }
        let pv = PvHeader::read(&sector[pv_at..]).expect("bounds checked above");
        let pv_uuid = Uuid::from_raw(pv.uuid).ok_or(LabelError::Uuid)?;
        let mut at = pv_at + size_of::<PvHeaderWire>();
        let data_areas = areas(sector, &mut at)?;
        let metadata_areas = areas(sector, &mut at)?;
        Ok(Self {
            sector: index,
            pv_uuid,
            device_size: pv.device_size,
            data_areas,
            metadata_areas,
        })
    }
}

/// Reads a zero-terminated list of areas starting at `*at`, leaving `*at` after the terminator.
fn areas(sector: &[u8], at: &mut usize) -> Result<Vec<Area>, LabelError> {
    let mut out = Vec::new();
    loop {
        let entry = sector
            .get(*at..)
            .and_then(AreaEntry::read)
            .ok_or(LabelError::Unterminated)?;
        *at += size_of::<AreaEntryWire>();
        if entry.offset == 0 && entry.size == 0 {
            return Ok(out);
        }
        out.push(Area {
            offset: entry.offset,
            size: entry.size,
        });
    }
}

/// A PV label that is missing or not valid.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Error)]
#[non_exhaustive]
pub enum LabelError {
    /// No sector among the first four starts with `LABELONE`.
    #[error("no LVM label in the first four sectors")]
    NotFound,
    /// The label's recorded sector number is not the sector it is in.
    #[error("the LVM label records sector {recorded}, not the one it is in")]
    SectorNumber {
        /// The recorded number.
        recorded: u64,
    },
    /// The label checksum does not match.
    #[error("the LVM label checksum does not match")]
    Checksum,
    /// The label type is not `LVM2 001`.
    #[error("the LVM label type is not LVM2 001")]
    Type,
    /// The PV header offset leaves no room for the PV header.
    #[error("the LVM PV header offset {0} is not valid")]
    HeaderOffset(u32),
    /// The PV UUID is not 32 ASCII letters and digits.
    #[error("the LVM PV UUID is not valid")]
    Uuid,
    /// An area list runs off the end of the sector.
    #[error("an LVM PV header area list is not terminated")]
    Unterminated,
}

#[cfg(test)]
pub(crate) mod tests {
    use alloc::string::ToString;

    use super::*;

    /// A valid label in sector 1 with one data area and one metadata area.
    pub(crate) fn sector() -> [u8; SECTOR] {
        let mut s = [0u8; SECTOR];
        let header = LabelHeader {
            id: LABEL_ID,
            sector: 1,
            checksum: 0,
            pv_header_offset: 32,
            label_type: LABEL_TYPE,
        };
        s[..size_of::<LabelHeaderWire>()].copy_from_slice(&header.bytes());
        let pv = PvHeader {
            uuid: *b"abcdefghijklmnopqrstuvwxyz012345",
            device_size: 64 << 20,
        };
        let pv_at = size_of::<LabelHeaderWire>();
        s[pv_at..pv_at + size_of::<PvHeaderWire>()].copy_from_slice(&pv.bytes());
        // Data area (1 MiB, to the end), terminator, metadata area (4096, ~1 MiB), terminator.
        let data = AreaEntry {
            offset: 1 << 20,
            size: 0,
        };
        let metadata = AreaEntry {
            offset: 4096,
            size: (1 << 20) - 4096,
        };
        let terminator = AreaEntry { offset: 0, size: 0 };
        let mut at = pv_at + size_of::<PvHeaderWire>();
        for area in [data, terminator, metadata, terminator] {
            s[at..at + size_of::<AreaEntryWire>()].copy_from_slice(&area.bytes());
            at += size_of::<AreaEntryWire>();
        }
        seal(&mut s);
        s
    }

    pub(crate) fn seal(s: &mut [u8; SECTOR]) {
        let sum = crc::checksum(&s[20..]);
        let mut header = LabelHeader::read(s).expect("a label sector holds its header");
        header.checksum = sum;
        s[..size_of::<LabelHeaderWire>()].copy_from_slice(&header.bytes());
    }

    #[test]
    fn label_wire_records_have_exact_little_endian_bytes() {
        let header = LabelHeader {
            id: LABEL_ID,
            sector: 0x0102_0304_0506_0708,
            checksum: 0x1122_3344,
            pv_header_offset: 0x5566_7788,
            label_type: LABEL_TYPE,
        };
        let fixture = [
            b'L', b'A', b'B', b'E', b'L', b'O', b'N', b'E', 0x08, 0x07, 0x06, 0x05, 0x04, 0x03,
            0x02, 0x01, 0x44, 0x33, 0x22, 0x11, 0x88, 0x77, 0x66, 0x55, b'L', b'V', b'M', b'2',
            b' ', b'0', b'0', b'1',
        ];
        assert_eq!(header.bytes(), fixture);
        assert_eq!(LabelHeader::read(&fixture), Some(header));

        let pv = PvHeader {
            uuid: *b"abcdefghijklmnopqrstuvwxyz012345",
            device_size: 0x0102_0304_0506_0708,
        };
        let fixture = [
            b'a', b'b', b'c', b'd', b'e', b'f', b'g', b'h', b'i', b'j', b'k', b'l', b'm', b'n',
            b'o', b'p', b'q', b'r', b's', b't', b'u', b'v', b'w', b'x', b'y', b'z', b'0', b'1',
            b'2', b'3', b'4', b'5', 0x08, 0x07, 0x06, 0x05, 0x04, 0x03, 0x02, 0x01,
        ];
        assert_eq!(pv.bytes(), fixture);
        assert_eq!(PvHeader::read(&fixture), Some(pv));

        let area = AreaEntry {
            offset: 0x0102_0304_0506_0708,
            size: 0x1112_1314_1516_1718,
        };
        let fixture = [
            0x08, 0x07, 0x06, 0x05, 0x04, 0x03, 0x02, 0x01, 0x18, 0x17, 0x16, 0x15, 0x14, 0x13,
            0x12, 0x11,
        ];
        assert_eq!(area.bytes(), fixture);
        assert_eq!(AreaEntry::read(&fixture), Some(area));
    }

    #[test]
    fn uuids_round_trip() {
        let text = "l4QNdM-ZFBH-Adli-LGLH-Bqf0-fUql-GsZOc7";
        let uuid = Uuid::parse(text).expect("valid");
        assert_eq!(uuid.to_string(), text);
        assert_eq!(&uuid.as_bytes()[..6], b"l4QNdM");
        assert_eq!(Uuid::parse("l4QNdMZFBH-Adli-LGLH-Bqf0-fUql-GsZOc7"), None);
        assert_eq!(
            Uuid::parse("l4QNdM-ZFBH-Adli-LGLH-Bqf0-fUql-GsZOc7-x"),
            None
        );
        assert_eq!(Uuid::parse("l4QNd!-ZFBH-Adli-LGLH-Bqf0-fUql-GsZOc7"), None);
    }

    #[test]
    fn a_label_in_any_of_the_first_sectors_is_found() {
        let mut start = [0u8; SECTOR * LABEL_SECTORS];
        start[SECTOR..2 * SECTOR].copy_from_slice(&sector());
        let label = PvLabel::find(&start).expect("valid");
        assert_eq!(label.sector, 1);
        assert_eq!(label.device_size, 64 << 20);
        assert_eq!(
            label.data_areas,
            [Area {
                offset: 1 << 20,
                size: 0
            }]
        );
        assert_eq!(
            label.metadata_areas,
            [Area {
                offset: 4096,
                size: (1 << 20) - 4096
            }]
        );
        // The same label copied to sector 2 records the wrong sector.
        let mut moved = [0u8; SECTOR * LABEL_SECTORS];
        moved[2 * SECTOR..3 * SECTOR].copy_from_slice(&sector());
        assert_eq!(
            PvLabel::find(&moved),
            Err(LabelError::SectorNumber { recorded: 1 })
        );
        assert_eq!(
            PvLabel::find(&[0; SECTOR * LABEL_SECTORS]),
            Err(LabelError::NotFound)
        );
    }

    #[test]
    fn invalid_fields_are_named() {
        type Edit = fn(&mut [u8; SECTOR]);
        let cases: [(Edit, LabelError); 5] = [
            (|s| s[100] ^= 1, LabelError::Checksum),
            (|s| s[31] = b'2', LabelError::Type),
            (|s| s[20] = 8, LabelError::HeaderOffset(8)),
            (|s| s[40] = b'-', LabelError::Uuid),
            (|s| s[72..SECTOR].fill(1), LabelError::Unterminated),
        ];
        for (edit, error) in cases {
            let mut s = sector();
            edit(&mut s);
            if error != LabelError::Checksum {
                seal(&mut s);
            }
            assert_eq!(PvLabel::parse(&s, 1), Err(error));
        }
    }
}
