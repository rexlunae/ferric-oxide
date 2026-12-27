//! The LUKS1 partition header (LUKS1 On-Disk Format Specification 1.2.3, section 3, figures 1
//! and 2, and the constants of section 5).
//!
//! The header is 592 bytes at sector 0: the cipher, mode and hash names, the payload offset, the
//! volume ("master") key length and its PBKDF2 digest, the UUID, and eight 48-byte key slots.

use alloc::string::String;

use thiserror::Error;

use crate::bytes::c_string;
use crate::hash::HashAlg;
use crate::wire::record;

/// The size of the LUKS1 header, in bytes.
pub const HEADER_LEN: usize = 592;
/// The magic both LUKS1 and the primary LUKS2 header start with.
pub const MAGIC: [u8; 6] = *b"LUKS\xba\xbe";
/// The number of key slots.
pub const KEY_SLOTS: usize = 8;
/// The length of the volume-key digest.
pub const DIGEST_LEN: usize = 20;
/// The length of the PBKDF2 salts.
pub const SALT_LEN: usize = 32;
/// LUKS1 counts offsets in 512-byte sectors.
pub const SECTOR: u64 = 512;
/// The `active` value of a disabled key slot.
pub const KEY_DISABLED: u32 = 0x0000_dead;
/// The `active` value of an enabled key slot.
pub const KEY_ENABLED: u32 = 0x00ac_71f3;
/// The largest volume key this crate accepts, in bytes (a 512-bit XTS key).
pub const MAX_KEY_BYTES: u32 = 64;
/// The largest stripe count this crate accepts. The specification lets the creator choose;
/// every known implementation uses 4000, and the bound keeps a hostile header from making the
/// reader allocate gigabytes of key material.
pub const MAX_STRIPES: u32 = 65_536;

record!(
    /// The fixed 208-byte prefix of a LUKS1 header (specification figure 1).
    Luks1Header,
    Luks1HeaderWire,
    208,
    {
        magic: [u8; 6],
        version: u16,
        cipher_name: [u8; 32],
        cipher_mode: [u8; 32],
        hash_spec: [u8; 32],
        payload_offset: u32,
        key_bytes: u32,
        mk_digest: [u8; DIGEST_LEN],
        mk_digest_salt: [u8; SALT_LEN],
        mk_digest_iterations: u32,
        uuid: [u8; 40],
    }
);

record!(
    /// One 48-byte LUKS1 key slot (specification figure 2).
    Luks1Keyslot,
    Luks1KeyslotWire,
    48,
    {
        state: u32,
        iterations: u32,
        salt: [u8; SALT_LEN],
        key_material_offset: u32,
        stripes: u32,
    }
);

const SLOT_OFFSET: usize = core::mem::size_of::<Luks1HeaderWire>();
const SLOT_LEN: usize = core::mem::size_of::<Luks1KeyslotWire>();
const _: () = {
    assert!(SLOT_OFFSET == 208);
    assert!(SLOT_LEN == 48);
    assert!(SLOT_OFFSET + KEY_SLOTS * SLOT_LEN == HEADER_LEN);
};

/// A parsed LUKS1 header.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Luks1 {
    /// The cipher name, such as `aes`.
    pub cipher_name: String,
    /// The cipher mode, such as `xts-plain64`.
    pub cipher_mode: String,
    /// The hash for PBKDF2 and the AF splitter.
    pub hash: HashAlg,
    /// The start of the encrypted payload, in 512-byte sectors.
    pub payload_offset: u32,
    /// The volume key length in bytes.
    pub key_bytes: u32,
    /// PBKDF2 of the volume key, to recognise the right key.
    pub mk_digest: [u8; DIGEST_LEN],
    /// The salt of [`Self::mk_digest`].
    pub mk_digest_salt: [u8; SALT_LEN],
    /// The PBKDF2 iterations of [`Self::mk_digest`].
    pub mk_digest_iterations: u32,
    /// The partition UUID, as text.
    pub uuid: String,
    /// The eight key slots.
    pub keyslots: [Keyslot; KEY_SLOTS],
}

/// One LUKS1 key slot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Keyslot {
    /// Whether the slot holds a key.
    pub enabled: bool,
    /// The PBKDF2 iterations for the passphrase.
    pub iterations: u32,
    /// The PBKDF2 salt for the passphrase.
    pub salt: [u8; SALT_LEN],
    /// The start of the slot's key material, in 512-byte sectors.
    pub key_material_offset: u32,
    /// The anti-forensic stripe count.
    pub stripes: u32,
}

impl Luks1 {
    /// Parses the header from the first [`HEADER_LEN`] bytes of the device.
    ///
    /// # Errors
    ///
    /// A [`Luks1Error`] naming the first field that is not valid.
    pub fn parse(header: &[u8; HEADER_LEN]) -> Result<Self, Luks1Error> {
        let record =
            Luks1Header::read(header).expect("a 592-byte header holds the fixed header fields");
        if record.magic != MAGIC {
            return Err(Luks1Error::Magic);
        }
        if record.version != 1 {
            return Err(Luks1Error::Version(record.version));
        }
        let string = |field: &[u8], name: &'static str| {
            c_string(field).ok_or(Luks1Error::String { field: name })
        };
        if record.key_bytes == 0 || record.key_bytes > MAX_KEY_BYTES {
            return Err(Luks1Error::KeyBytes(record.key_bytes));
        }
        if record.mk_digest_iterations == 0 {
            return Err(Luks1Error::DigestIterations);
        }
        let mut keyslots = [Keyslot {
            enabled: false,
            iterations: 0,
            salt: [0; SALT_LEN],
            key_material_offset: 0,
            stripes: 0,
        }; KEY_SLOTS];
        for (index, slot) in keyslots.iter_mut().enumerate() {
            *slot = parse_slot(header, index)?;
        }
        Ok(Self {
            cipher_name: string(&record.cipher_name, "cipher-name")?,
            cipher_mode: string(&record.cipher_mode, "cipher-mode")?,
            hash: HashAlg::from_name(&string(&record.hash_spec, "hash-spec")?),
            payload_offset: record.payload_offset,
            key_bytes: record.key_bytes,
            mk_digest: record.mk_digest,
            mk_digest_salt: record.mk_digest_salt,
            mk_digest_iterations: record.mk_digest_iterations,
            uuid: string(&record.uuid, "uuid")?,
            keyslots,
        })
    }

    /// The start of the encrypted payload, in bytes.
    pub fn payload_offset_bytes(&self) -> u64 {
        u64::from(self.payload_offset) * SECTOR
    }
}

fn parse_slot(header: &[u8], index: usize) -> Result<Keyslot, Luks1Error> {
    let base = SLOT_OFFSET + index * SLOT_LEN;
    let record = Luks1Keyslot::read(&header[base..])
        .expect("each of the eight key slots fits in the 592-byte header");
    let enabled = match record.state {
        KEY_ENABLED => true,
        KEY_DISABLED => false,
        value => return Err(Luks1Error::SlotState { slot: index, value }),
    };
    let slot = Keyslot {
        enabled,
        iterations: record.iterations,
        salt: record.salt,
        key_material_offset: record.key_material_offset,
        stripes: record.stripes,
    };
    if !enabled {
        return Ok(slot);
    }
    if slot.iterations == 0 {
        return Err(Luks1Error::SlotIterations { slot: index });
    }
    if slot.stripes == 0 || slot.stripes > MAX_STRIPES {
        return Err(Luks1Error::Stripes {
            slot: index,
            stripes: slot.stripes,
        });
    }
    // Key material starts after the header (section 4.1 puts it at sector 592 / 512 + 1 or later).
    if u64::from(slot.key_material_offset) * SECTOR < HEADER_LEN as u64 {
        return Err(Luks1Error::KeyMaterialOffset { slot: index });
    }
    Ok(slot)
}

/// A LUKS1 header field that is not valid.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Error)]
#[non_exhaustive]
pub enum Luks1Error {
    /// The magic is not `LUKS\xba\xbe`.
    #[error("not a LUKS header: wrong magic")]
    Magic,
    /// The version is not 1.
    #[error("LUKS header version {0} is not 1")]
    Version(u16),
    /// A string field has no NUL terminator or is not ASCII.
    #[error("LUKS1 header field {field} is not a NUL-terminated ASCII string")]
    String {
        /// The field's name in the specification.
        field: &'static str,
    },
    /// The volume key length is zero or larger than [`MAX_KEY_BYTES`].
    #[error("LUKS1 volume key length {0} is not supported")]
    KeyBytes(u32),
    /// The volume-key digest has zero iterations.
    #[error("LUKS1 volume-key digest has zero iterations")]
    DigestIterations,
    /// A key slot's `active` field is neither the enabled nor the disabled magic.
    #[error("LUKS1 key slot {slot} has state {value:#010x}, neither enabled nor disabled")]
    SlotState {
        /// The slot index, from 0.
        slot: usize,
        /// The `active` value.
        value: u32,
    },
    /// An enabled key slot has zero PBKDF2 iterations.
    #[error("LUKS1 key slot {slot} has zero iterations")]
    SlotIterations {
        /// The slot index, from 0.
        slot: usize,
    },
    /// An enabled key slot's stripe count is zero or larger than [`MAX_STRIPES`].
    #[error("LUKS1 key slot {slot} has {stripes} stripes")]
    Stripes {
        /// The slot index, from 0.
        slot: usize,
        /// The stripe count.
        stripes: u32,
    },
    /// An enabled key slot's key material overlaps the header.
    #[error("LUKS1 key slot {slot}'s key material overlaps the header")]
    KeyMaterialOffset {
        /// The slot index, from 0.
        slot: usize,
    },
}

#[cfg(test)]
pub(crate) mod tests {
    use core::mem::size_of;

    use crate::wire::padded;

    use super::*;

    /// A valid header with slot 0 enabled, for tests to mutate.
    pub(crate) fn header() -> [u8; HEADER_LEN] {
        let mut h = [0u8; HEADER_LEN];
        let header = Luks1Header {
            magic: MAGIC,
            version: 1,
            cipher_name: padded(b"aes"),
            cipher_mode: padded(b"xts-plain64"),
            hash_spec: padded(b"sha256"),
            payload_offset: 4096,
            key_bytes: 32,
            mk_digest: [0; DIGEST_LEN],
            mk_digest_salt: [0; SALT_LEN],
            mk_digest_iterations: 1000,
            uuid: padded(b"uuid"),
        };
        h[..size_of::<Luks1HeaderWire>()].copy_from_slice(&header.bytes());
        for index in 0..KEY_SLOTS {
            let base = SLOT_OFFSET + index * SLOT_LEN;
            let state = if index == 0 {
                KEY_ENABLED
            } else {
                KEY_DISABLED
            };
            let offset = 8 + 256 * index as u32;
            let slot = Luks1Keyslot {
                state,
                iterations: 1000,
                salt: [0; SALT_LEN],
                key_material_offset: offset,
                stripes: 4000,
            };
            h[base..base + size_of::<Luks1KeyslotWire>()].copy_from_slice(&slot.bytes());
        }
        h
    }

    #[test]
    fn luks1_wire_records_have_exact_big_endian_bytes() {
        let header = Luks1Header {
            magic: MAGIC,
            version: 0x0102,
            cipher_name: [0x03; 32],
            cipher_mode: [0x04; 32],
            hash_spec: [0x05; 32],
            payload_offset: 0x1112_1314,
            key_bytes: 0x2122_2324,
            mk_digest: [0x33; DIGEST_LEN],
            mk_digest_salt: [0x44; SALT_LEN],
            mk_digest_iterations: 0x5152_5354,
            uuid: [0x06; 40],
        };
        let fixture = [
            0x4c, 0x55, 0x4b, 0x53, 0xba, 0xbe, 0x01, 0x02, 0x03, 0x03, 0x03, 0x03, 0x03, 0x03,
            0x03, 0x03, 0x03, 0x03, 0x03, 0x03, 0x03, 0x03, 0x03, 0x03, 0x03, 0x03, 0x03, 0x03,
            0x03, 0x03, 0x03, 0x03, 0x03, 0x03, 0x03, 0x03, 0x03, 0x03, 0x03, 0x03, 0x04, 0x04,
            0x04, 0x04, 0x04, 0x04, 0x04, 0x04, 0x04, 0x04, 0x04, 0x04, 0x04, 0x04, 0x04, 0x04,
            0x04, 0x04, 0x04, 0x04, 0x04, 0x04, 0x04, 0x04, 0x04, 0x04, 0x04, 0x04, 0x04, 0x04,
            0x04, 0x04, 0x05, 0x05, 0x05, 0x05, 0x05, 0x05, 0x05, 0x05, 0x05, 0x05, 0x05, 0x05,
            0x05, 0x05, 0x05, 0x05, 0x05, 0x05, 0x05, 0x05, 0x05, 0x05, 0x05, 0x05, 0x05, 0x05,
            0x05, 0x05, 0x05, 0x05, 0x05, 0x05, 0x11, 0x12, 0x13, 0x14, 0x21, 0x22, 0x23, 0x24,
            0x33, 0x33, 0x33, 0x33, 0x33, 0x33, 0x33, 0x33, 0x33, 0x33, 0x33, 0x33, 0x33, 0x33,
            0x33, 0x33, 0x33, 0x33, 0x33, 0x33, 0x44, 0x44, 0x44, 0x44, 0x44, 0x44, 0x44, 0x44,
            0x44, 0x44, 0x44, 0x44, 0x44, 0x44, 0x44, 0x44, 0x44, 0x44, 0x44, 0x44, 0x44, 0x44,
            0x44, 0x44, 0x44, 0x44, 0x44, 0x44, 0x44, 0x44, 0x44, 0x44, 0x51, 0x52, 0x53, 0x54,
            0x06, 0x06, 0x06, 0x06, 0x06, 0x06, 0x06, 0x06, 0x06, 0x06, 0x06, 0x06, 0x06, 0x06,
            0x06, 0x06, 0x06, 0x06, 0x06, 0x06, 0x06, 0x06, 0x06, 0x06, 0x06, 0x06, 0x06, 0x06,
            0x06, 0x06, 0x06, 0x06, 0x06, 0x06, 0x06, 0x06, 0x06, 0x06, 0x06, 0x06,
        ];
        assert_eq!(header.bytes(), fixture);
        assert_eq!(Luks1Header::read(&fixture), Some(header));

        let slot = Luks1Keyslot {
            state: KEY_ENABLED,
            iterations: 0x0102_0304,
            salt: [0xaa; SALT_LEN],
            key_material_offset: 0x1112_1314,
            stripes: 0x2122_2324,
        };
        let fixture = [
            0x00, 0xac, 0x71, 0xf3, 0x01, 0x02, 0x03, 0x04, 0xaa, 0xaa, 0xaa, 0xaa, 0xaa, 0xaa,
            0xaa, 0xaa, 0xaa, 0xaa, 0xaa, 0xaa, 0xaa, 0xaa, 0xaa, 0xaa, 0xaa, 0xaa, 0xaa, 0xaa,
            0xaa, 0xaa, 0xaa, 0xaa, 0xaa, 0xaa, 0xaa, 0xaa, 0xaa, 0xaa, 0xaa, 0xaa, 0x11, 0x12,
            0x13, 0x14, 0x21, 0x22, 0x23, 0x24,
        ];
        assert_eq!(slot.bytes(), fixture);
        assert_eq!(Luks1Keyslot::read(&fixture), Some(slot));
    }

    #[test]
    fn a_valid_header_parses() {
        let parsed = Luks1::parse(&header()).expect("valid");
        assert_eq!(parsed.cipher_name, "aes");
        assert_eq!(parsed.cipher_mode, "xts-plain64");
        assert_eq!(parsed.hash, HashAlg::Sha256);
        assert_eq!(parsed.payload_offset_bytes(), 4096 * 512);
        assert_eq!(parsed.key_bytes, 32);
        assert_eq!(parsed.uuid, "uuid");
        assert!(parsed.keyslots[0].enabled);
        assert!(!parsed.keyslots[1].enabled);
        assert_eq!(parsed.keyslots[0].stripes, 4000);
    }

    #[test]
    fn invalid_fields_are_named() {
        type Edit = fn(&mut [u8; HEADER_LEN]);
        let cases: [(Edit, Luks1Error); 9] = [
            (|h| h[0] = b'X', Luks1Error::Magic),
            (|h| h[7] = 2, Luks1Error::Version(2)),
            (
                |h| h[8..40].fill(b'a'),
                Luks1Error::String {
                    field: "cipher-name",
                },
            ),
            (|h| h[111] = 65, Luks1Error::KeyBytes(65)),
            (|h| h[164..168].fill(0), Luks1Error::DigestIterations),
            (
                |h| h[SLOT_OFFSET + 48..SLOT_OFFSET + 52].fill(1),
                Luks1Error::SlotState {
                    slot: 1,
                    value: 0x0101_0101,
                },
            ),
            (
                |h| h[SLOT_OFFSET + 4..SLOT_OFFSET + 8].fill(0),
                Luks1Error::SlotIterations { slot: 0 },
            ),
            (
                |h| h[SLOT_OFFSET + 44..SLOT_OFFSET + 48].fill(0),
                Luks1Error::Stripes {
                    slot: 0,
                    stripes: 0,
                },
            ),
            (
                |h| h[SLOT_OFFSET + 40..SLOT_OFFSET + 44].fill(0),
                Luks1Error::KeyMaterialOffset { slot: 0 },
            ),
        ];
        for (mutate, error) in cases {
            let mut h = header();
            mutate(&mut h);
            assert_eq!(Luks1::parse(&h), Err(error));
        }
    }

    #[test]
    fn disabled_slots_are_not_checked() {
        let mut h = header();
        // Slot 3 is disabled; zero iterations and stripes there are fine.
        let base = SLOT_OFFSET + 3 * SLOT_LEN;
        h[base + 4..base + 48].fill(0);
        assert!(Luks1::parse(&h).is_ok());
    }
}
