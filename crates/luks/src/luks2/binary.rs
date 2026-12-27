//! The LUKS2 binary header (LUKS2 On-Disk Format Specification 1.1.4, section 2.1, figure 2 and
//! table 1).
//!
//! Each of the two header copies starts with one 4096-byte binary header, of which 512 bytes are
//! used, followed by the JSON area. The checksum covers the binary header and the JSON area
//! (`hdr_size` bytes in all) with the checksum field zeroed.

use alloc::string::String;

use subtle::ConstantTimeEq;
use thiserror::Error;

use crate::bytes::c_string;
use crate::hash::{HashAlg, MAX_DIGEST_LEN};
use crate::wire::record;

/// The size of the binary header, in bytes.
pub const BINARY_HEADER_LEN: usize = 4096;
/// The magic of the primary header (the same bytes as LUKS1's).
pub const MAGIC_PRIMARY: [u8; 6] = crate::luks1::MAGIC;
/// The magic of the secondary header.
pub const MAGIC_SECONDARY: [u8; 6] = *b"SKUL\xba\xbe";
/// The offsets the secondary header may start at, which are also the allowed `hdr_size` values
/// (table 1: 16 KiB to 4 MiB, each with a JSON area of `hdr_size - 4096` bytes).
pub const SECONDARY_OFFSETS: [u64; 9] = [
    0x4000, 0x8000, 0x1_0000, 0x2_0000, 0x4_0000, 0x8_0000, 0x10_0000, 0x20_0000, 0x40_0000,
];

const CHECKSUM_OFFSET: usize = 0x1c0;
const CHECKSUM_LEN: usize = 64;

record!(
    /// The 512-byte LUKS2 binary header (specification table 1).
    Luks2BinaryHeader,
    Luks2BinaryHeaderWire,
    512,
    {
        magic: [u8; 6],
        version: u16,
        hdr_size: u64,
        seqid: u64,
        label: [u8; 48],
        checksum_alg: [u8; 32],
        // Kept to hold the on-disk layout; this reader does not use the header salt.
        _salt: [u8; 64],
        uuid: [u8; 40],
        subsystem: [u8; 48],
        hdr_offset: u64,
        // Explicit reserved padding keeps the checksum at its specified offset.
        _padding: [u8; 184],
        checksum: [u8; CHECKSUM_LEN],
    }
);

const _: () = {
    assert!(core::mem::offset_of!(Luks2BinaryHeaderWire, checksum) == CHECKSUM_OFFSET);
    assert!(core::mem::size_of::<[u8; CHECKSUM_LEN]>() == CHECKSUM_LEN);
};

/// Which of the two header copies a binary header is.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum HeaderCopy {
    /// The copy at offset 0, with magic `LUKS\xba\xbe`.
    Primary,
    /// The copy after the primary JSON area, with magic `SKUL\xba\xbe`.
    Secondary,
}

/// A parsed LUKS2 binary header.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BinaryHeader {
    /// Which copy this is, from its magic.
    pub copy: HeaderCopy,
    /// The size of the header with its JSON area, in bytes.
    pub hdr_size: u64,
    /// The update counter; the copy with the higher value is the more recent.
    pub seqid: u64,
    /// The label, possibly empty.
    pub label: String,
    /// The checksum algorithm.
    pub checksum_alg: HashAlg,
    /// The device UUID, as text.
    pub uuid: String,
    /// The secondary label, possibly empty.
    pub subsystem: String,
    /// Where this copy says it is on the device, in bytes.
    pub hdr_offset: u64,
    checksum: [u8; CHECKSUM_LEN],
}

impl BinaryHeader {
    /// Parses a binary header.
    ///
    /// # Errors
    ///
    /// A [`BinaryHeaderError`] naming the first field that is not valid.
    pub fn parse(sector: &[u8; BINARY_HEADER_LEN]) -> Result<Self, BinaryHeaderError> {
        let record = Luks2BinaryHeader::read(sector)
            .expect("a 4096-byte sector holds the 512-byte binary header");
        let copy = if record.magic == MAGIC_PRIMARY {
            HeaderCopy::Primary
        } else if record.magic == MAGIC_SECONDARY {
            HeaderCopy::Secondary
        } else {
            return Err(BinaryHeaderError::Magic);
        };
        if record.version != 2 {
            return Err(BinaryHeaderError::Version(record.version));
        }
        if !SECONDARY_OFFSETS.contains(&record.hdr_size) {
            return Err(BinaryHeaderError::HeaderSize(record.hdr_size));
        }
        let string = |field: &[u8], name: &'static str| {
            c_string(field).ok_or(BinaryHeaderError::String { field: name })
        };
        let checksum_alg = HashAlg::from_name(&string(&record.checksum_alg, "csum_alg")?);
        if checksum_alg.output_len().is_none() {
            return Err(BinaryHeaderError::ChecksumAlg(checksum_alg));
        }
        Ok(Self {
            copy,
            hdr_size: record.hdr_size,
            seqid: record.seqid,
            label: string(&record.label, "label")?,
            checksum_alg,
            uuid: string(&record.uuid, "uuid")?,
            subsystem: string(&record.subsystem, "subsystem")?,
            hdr_offset: record.hdr_offset,
            checksum: record.checksum,
        })
    }

    /// The JSON area's size, in bytes.
    pub fn json_area_len(&self) -> u64 {
        self.hdr_size - BINARY_HEADER_LEN as u64
    }

    /// Checks the header checksum over `area`, the whole `hdr_size` bytes of this copy starting
    /// with the binary header.
    ///
    /// # Errors
    ///
    /// [`BinaryHeaderError::Checksum`] when it does not match, and
    /// [`BinaryHeaderError::AreaLength`] when `area` is not `hdr_size` bytes long.
    pub fn verify_checksum(&self, area: &[u8]) -> Result<(), BinaryHeaderError> {
        if area.len() as u64 != self.hdr_size {
            return Err(BinaryHeaderError::AreaLength);
        }
        let zeroed = [0u8; CHECKSUM_LEN];
        let parts = [
            &area[..CHECKSUM_OFFSET],
            &zeroed[..],
            &area[CHECKSUM_OFFSET + CHECKSUM_LEN..],
        ];
        let mut expected = [0u8; MAX_DIGEST_LEN];
        let len = self
            .checksum_alg
            .digest(&parts, &mut expected)
            .ok_or_else(|| BinaryHeaderError::ChecksumAlg(self.checksum_alg.clone()))?;
        // The rest of the 64-byte field must be zero (section 2.1), so compare all of it.
        expected[len..].fill(0);
        if bool::from(expected.ct_eq(&self.checksum)) {
            Ok(())
        } else {
            Err(BinaryHeaderError::Checksum)
        }
    }
}

/// A LUKS2 binary header that is not valid.
#[derive(Clone, Debug, PartialEq, Eq, Error)]
#[non_exhaustive]
pub enum BinaryHeaderError {
    /// Neither the primary nor the secondary magic.
    #[error("not a LUKS2 header: wrong magic")]
    Magic,
    /// The version is not 2.
    #[error("LUKS2 header version {0} is not 2")]
    Version(u16),
    /// `hdr_size` is not one of the sizes table 1 allows.
    #[error("LUKS2 header size {0:#x} is not one the specification allows")]
    HeaderSize(u64),
    /// A string field has no NUL terminator or is not ASCII.
    #[error("LUKS2 header field {field} is not a NUL-terminated ASCII string")]
    String {
        /// The field's name in the specification.
        field: &'static str,
    },
    /// The checksum algorithm is not one this crate implements.
    #[error("LUKS2 header checksum algorithm {} is not supported", .0.name())]
    ChecksumAlg(HashAlg),
    /// The bytes given to [`BinaryHeader::verify_checksum`] are not `hdr_size` long.
    #[error("the LUKS2 header area is not hdr_size bytes long")]
    AreaLength,
    /// The checksum does not match.
    #[error("LUKS2 header checksum does not match")]
    Checksum,
}

#[cfg(test)]
pub(crate) mod tests {
    use alloc::vec;
    use alloc::vec::Vec;
    use core::mem::size_of;

    use crate::wire::padded;

    use super::*;

    /// Builds one header copy of `hdr_size` bytes holding `json`, with a correct checksum.
    pub(crate) fn copy(copy: HeaderCopy, hdr_size: u64, seqid: u64, json: &str) -> Vec<u8> {
        let mut area = vec![0u8; hdr_size as usize];
        let (magic, offset) = match copy {
            HeaderCopy::Primary => (MAGIC_PRIMARY, 0),
            HeaderCopy::Secondary => (MAGIC_SECONDARY, hdr_size),
        };
        let header = Luks2BinaryHeader {
            magic,
            version: 2,
            hdr_size,
            seqid,
            label: padded(b"test"),
            checksum_alg: padded(b"sha256"),
            _salt: [0; 64],
            uuid: padded(b"uuid"),
            subsystem: [0; 48],
            hdr_offset: offset,
            _padding: [0; 184],
            checksum: [0; CHECKSUM_LEN],
        };
        area[..size_of::<Luks2BinaryHeaderWire>()].copy_from_slice(&header.bytes());
        area[BINARY_HEADER_LEN..BINARY_HEADER_LEN + json.len()].copy_from_slice(json.as_bytes());
        let mut sum = [0u8; MAX_DIGEST_LEN];
        HashAlg::Sha256.digest(&[&area], &mut sum).expect("sha256");
        area[CHECKSUM_OFFSET..CHECKSUM_OFFSET + 32].copy_from_slice(&sum[..32]);
        area
    }

    #[test]
    fn luks2_binary_wire_record_has_exact_big_endian_bytes() {
        let header = Luks2BinaryHeader {
            magic: MAGIC_PRIMARY,
            version: 0x0102,
            hdr_size: 0x0102_0304_0506_0708,
            seqid: 0x1112_1314_1516_1718,
            label: [0x22; 48],
            checksum_alg: [0x33; 32],
            _salt: [0x44; 64],
            uuid: [0x55; 40],
            subsystem: [0x66; 48],
            hdr_offset: 0x7172_7374_7576_7778,
            _padding: [0x88; 184],
            checksum: [0x99; CHECKSUM_LEN],
        };
        let fixture = [
            0x4c, 0x55, 0x4b, 0x53, 0xba, 0xbe, 0x01, 0x02, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06,
            0x07, 0x08, 0x11, 0x12, 0x13, 0x14, 0x15, 0x16, 0x17, 0x18, 0x22, 0x22, 0x22, 0x22,
            0x22, 0x22, 0x22, 0x22, 0x22, 0x22, 0x22, 0x22, 0x22, 0x22, 0x22, 0x22, 0x22, 0x22,
            0x22, 0x22, 0x22, 0x22, 0x22, 0x22, 0x22, 0x22, 0x22, 0x22, 0x22, 0x22, 0x22, 0x22,
            0x22, 0x22, 0x22, 0x22, 0x22, 0x22, 0x22, 0x22, 0x22, 0x22, 0x22, 0x22, 0x22, 0x22,
            0x22, 0x22, 0x33, 0x33, 0x33, 0x33, 0x33, 0x33, 0x33, 0x33, 0x33, 0x33, 0x33, 0x33,
            0x33, 0x33, 0x33, 0x33, 0x33, 0x33, 0x33, 0x33, 0x33, 0x33, 0x33, 0x33, 0x33, 0x33,
            0x33, 0x33, 0x33, 0x33, 0x33, 0x33, 0x44, 0x44, 0x44, 0x44, 0x44, 0x44, 0x44, 0x44,
            0x44, 0x44, 0x44, 0x44, 0x44, 0x44, 0x44, 0x44, 0x44, 0x44, 0x44, 0x44, 0x44, 0x44,
            0x44, 0x44, 0x44, 0x44, 0x44, 0x44, 0x44, 0x44, 0x44, 0x44, 0x44, 0x44, 0x44, 0x44,
            0x44, 0x44, 0x44, 0x44, 0x44, 0x44, 0x44, 0x44, 0x44, 0x44, 0x44, 0x44, 0x44, 0x44,
            0x44, 0x44, 0x44, 0x44, 0x44, 0x44, 0x44, 0x44, 0x44, 0x44, 0x44, 0x44, 0x44, 0x44,
            0x55, 0x55, 0x55, 0x55, 0x55, 0x55, 0x55, 0x55, 0x55, 0x55, 0x55, 0x55, 0x55, 0x55,
            0x55, 0x55, 0x55, 0x55, 0x55, 0x55, 0x55, 0x55, 0x55, 0x55, 0x55, 0x55, 0x55, 0x55,
            0x55, 0x55, 0x55, 0x55, 0x55, 0x55, 0x55, 0x55, 0x55, 0x55, 0x55, 0x55, 0x66, 0x66,
            0x66, 0x66, 0x66, 0x66, 0x66, 0x66, 0x66, 0x66, 0x66, 0x66, 0x66, 0x66, 0x66, 0x66,
            0x66, 0x66, 0x66, 0x66, 0x66, 0x66, 0x66, 0x66, 0x66, 0x66, 0x66, 0x66, 0x66, 0x66,
            0x66, 0x66, 0x66, 0x66, 0x66, 0x66, 0x66, 0x66, 0x66, 0x66, 0x66, 0x66, 0x66, 0x66,
            0x66, 0x66, 0x66, 0x66, 0x71, 0x72, 0x73, 0x74, 0x75, 0x76, 0x77, 0x78, 0x88, 0x88,
            0x88, 0x88, 0x88, 0x88, 0x88, 0x88, 0x88, 0x88, 0x88, 0x88, 0x88, 0x88, 0x88, 0x88,
            0x88, 0x88, 0x88, 0x88, 0x88, 0x88, 0x88, 0x88, 0x88, 0x88, 0x88, 0x88, 0x88, 0x88,
            0x88, 0x88, 0x88, 0x88, 0x88, 0x88, 0x88, 0x88, 0x88, 0x88, 0x88, 0x88, 0x88, 0x88,
            0x88, 0x88, 0x88, 0x88, 0x88, 0x88, 0x88, 0x88, 0x88, 0x88, 0x88, 0x88, 0x88, 0x88,
            0x88, 0x88, 0x88, 0x88, 0x88, 0x88, 0x88, 0x88, 0x88, 0x88, 0x88, 0x88, 0x88, 0x88,
            0x88, 0x88, 0x88, 0x88, 0x88, 0x88, 0x88, 0x88, 0x88, 0x88, 0x88, 0x88, 0x88, 0x88,
            0x88, 0x88, 0x88, 0x88, 0x88, 0x88, 0x88, 0x88, 0x88, 0x88, 0x88, 0x88, 0x88, 0x88,
            0x88, 0x88, 0x88, 0x88, 0x88, 0x88, 0x88, 0x88, 0x88, 0x88, 0x88, 0x88, 0x88, 0x88,
            0x88, 0x88, 0x88, 0x88, 0x88, 0x88, 0x88, 0x88, 0x88, 0x88, 0x88, 0x88, 0x88, 0x88,
            0x88, 0x88, 0x88, 0x88, 0x88, 0x88, 0x88, 0x88, 0x88, 0x88, 0x88, 0x88, 0x88, 0x88,
            0x88, 0x88, 0x88, 0x88, 0x88, 0x88, 0x88, 0x88, 0x88, 0x88, 0x88, 0x88, 0x88, 0x88,
            0x88, 0x88, 0x88, 0x88, 0x88, 0x88, 0x88, 0x88, 0x88, 0x88, 0x88, 0x88, 0x88, 0x88,
            0x88, 0x88, 0x88, 0x88, 0x88, 0x88, 0x88, 0x88, 0x88, 0x88, 0x88, 0x88, 0x88, 0x88,
            0x99, 0x99, 0x99, 0x99, 0x99, 0x99, 0x99, 0x99, 0x99, 0x99, 0x99, 0x99, 0x99, 0x99,
            0x99, 0x99, 0x99, 0x99, 0x99, 0x99, 0x99, 0x99, 0x99, 0x99, 0x99, 0x99, 0x99, 0x99,
            0x99, 0x99, 0x99, 0x99, 0x99, 0x99, 0x99, 0x99, 0x99, 0x99, 0x99, 0x99, 0x99, 0x99,
            0x99, 0x99, 0x99, 0x99, 0x99, 0x99, 0x99, 0x99, 0x99, 0x99, 0x99, 0x99, 0x99, 0x99,
            0x99, 0x99, 0x99, 0x99, 0x99, 0x99, 0x99, 0x99,
        ];
        assert_eq!(header.bytes(), fixture);
        assert_eq!(Luks2BinaryHeader::read(&fixture), Some(header));
    }

    fn sector(area: &[u8]) -> &[u8; BINARY_HEADER_LEN] {
        area[..BINARY_HEADER_LEN].try_into().expect("4 KiB")
    }

    #[test]
    fn a_valid_copy_parses_and_verifies() {
        let area = copy(HeaderCopy::Secondary, 0x4000, 7, "{}");
        let header = BinaryHeader::parse(sector(&area)).expect("valid");
        assert_eq!(header.copy, HeaderCopy::Secondary);
        assert_eq!(header.hdr_size, 0x4000);
        assert_eq!(header.json_area_len(), 0x3000);
        assert_eq!(header.seqid, 7);
        assert_eq!(header.label, "test");
        assert_eq!(header.uuid, "uuid");
        assert_eq!(header.subsystem, "");
        assert_eq!(header.hdr_offset, 0x4000);
        assert_eq!(header.verify_checksum(&area), Ok(()));
        assert_eq!(
            header.verify_checksum(&area[..100]),
            Err(BinaryHeaderError::AreaLength)
        );
    }

    #[test]
    fn any_changed_byte_breaks_the_checksum() {
        let area = copy(HeaderCopy::Primary, 0x4000, 1, "{}");
        // The salt, the padding, the stored checksum (including its zero tail) and the JSON
        // area are all covered.
        for offset in [
            110,
            300,
            CHECKSUM_OFFSET,
            CHECKSUM_OFFSET + 40,
            BINARY_HEADER_LEN + 1,
            0x3fff,
        ] {
            let mut changed = area.clone();
            changed[offset] ^= 1;
            let header = BinaryHeader::parse(sector(&changed)).expect("still parses");
            assert_eq!(
                header.verify_checksum(&changed),
                Err(BinaryHeaderError::Checksum),
                "offset {offset:#x}"
            );
        }
    }

    #[test]
    fn invalid_fields_are_named() {
        let area = copy(HeaderCopy::Primary, 0x4000, 1, "{}");
        type Edit = fn(&mut [u8]);
        let cases: [(Edit, BinaryHeaderError); 5] = [
            (|a| a[1] = 0, BinaryHeaderError::Magic),
            (|a| a[7] = 1, BinaryHeaderError::Version(1)),
            (|a| a[14] = 0x50, BinaryHeaderError::HeaderSize(0x5000)),
            (
                |a| a[24..72].fill(b'x'),
                BinaryHeaderError::String { field: "label" },
            ),
            (
                |a| a[72..78].copy_from_slice(b"md5\0\0\0"),
                BinaryHeaderError::ChecksumAlg(HashAlg::Other("md5".into())),
            ),
        ];
        for (mutate, error) in cases {
            let mut changed = area.clone();
            mutate(&mut changed);
            assert_eq!(BinaryHeader::parse(sector(&changed)), Err(error));
        }
    }
}
