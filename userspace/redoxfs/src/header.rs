use core::ops::{Deref, DerefMut};
use core::{fmt, mem, slice};
use simple_endian::LittleEndian;

use aes::Aes128;
use xts_mode::{get_tweak_default, Xts128};

use crate::wire::write_le;
use crate::{AllocList, BlockPtr, KeySlot, ReleaseList, Tree, BLOCK_SIZE, SIGNATURE, VERSION};

pub const HEADER_RING: u64 = 256;

/// The header of the filesystem
#[derive(Clone, Copy)]
#[repr(C, packed)]
pub struct Header {
    /// Signature, should be SIGNATURE
    pub signature: [u8; 8],
    /// Version, should be VERSION
    pub version: LittleEndian<u64>,
    /// Disk ID, a 128-bit unique identifier
    pub uuid: [u8; 16],
    /// Disk size, in number of BLOCK_SIZE sectors
    pub size: LittleEndian<u64>,
    /// Generation of header
    pub generation: LittleEndian<u64>,
    /// Block of first tree node
    pub tree: BlockPtr<Tree>,
    /// Block of last alloc node
    pub alloc: BlockPtr<AllocList>,
    /// Key slots
    pub key_slots: [KeySlot; 64],
    /// Nodes pending release, may be null
    pub release: BlockPtr<ReleaseList>,
    /// Padding
    pub padding: [u8; BLOCK_SIZE as usize - 3192],
    /// encrypted hash of header data without hash, set to hash and padded if disk is not encrypted
    pub encrypted_hash: [u8; 16],
    /// hash of header data without hash
    pub hash: LittleEndian<u64>,
}

impl Header {
    #[cfg(feature = "std")]
    pub fn new(size: u64) -> Header {
        let uuid = uuid::Uuid::new_v4();
        let mut header = Header {
            signature: *SIGNATURE,
            version: VERSION.into(),
            uuid: *uuid.as_bytes(),
            size: size.into(),
            ..Default::default()
        };
        header.update_hash(None);
        header
    }

    pub fn valid(&self) -> bool {
        if &self.signature != SIGNATURE {
            // Signature does not match
            return false;
        }

        if u64::from(self.version) != VERSION {
            // Version does not match
            return false;
        }

        if u64::from(self.hash) != self.create_hash() {
            // Hash does not match
            return false;
        }

        // All tests passed, header is valid
        true
    }

    pub fn uuid(&self) -> [u8; 16] {
        self.uuid
    }

    pub fn size(&self) -> u64 {
        u64::from(self.size)
    }

    pub fn generation(&self) -> u64 {
        u64::from(self.generation)
    }

    fn create_hash(&self) -> u64 {
        // Calculate part of header to hash (everything before the hashes)
        let end = mem::size_of_val(self)
            - mem::size_of_val(&{ self.hash })
            - mem::size_of_val(&{ self.encrypted_hash });
        seahash::hash(&self[..end])
    }

    fn create_encrypted_hash(&self, cipher_opt: Option<&Xts128<Aes128>>) -> [u8; 16] {
        let mut encrypted_hash = [0; 16];
        write_le(&mut encrypted_hash[..8], self.hash);
        if let Some(cipher) = cipher_opt {
            let mut block = aes::Block::from(encrypted_hash);
            cipher.encrypt_area(
                &mut block,
                BLOCK_SIZE as usize,
                self.generation().into(),
                get_tweak_default,
            );
            encrypted_hash = block.into();
        }
        encrypted_hash
    }

    pub fn encrypted(&self) -> bool {
        (self.encrypted_hash) != self.create_encrypted_hash(None)
    }

    pub fn cipher(&self, password: &[u8]) -> Option<Xts128<Aes128>> {
        let hash = self.create_encrypted_hash(None);
        for slot in self.key_slots.iter() {
            //TODO: handle errors
            let cipher = slot.cipher(password).unwrap();
            let mut block = aes::Block::from(self.encrypted_hash);
            cipher.decrypt_area(
                &mut block,
                BLOCK_SIZE as usize,
                self.generation().into(),
                get_tweak_default,
            );
            if block == aes::Block::from(hash) {
                return Some(cipher);
            }
        }
        None
    }

    fn update_hash(&mut self, cipher_opt: Option<&Xts128<Aes128>>) {
        self.hash = self.create_hash().into();
        // Make sure to do this second, it relies on the hash being up to date
        self.encrypted_hash = self.create_encrypted_hash(cipher_opt);
    }

    pub fn update(&mut self, cipher_opt: Option<&Xts128<Aes128>>) -> u64 {
        let mut generation = self.generation();
        generation += 1;
        self.generation = generation.into();
        self.update_hash(cipher_opt);
        generation
    }
}

impl Default for Header {
    fn default() -> Self {
        Self {
            signature: [0; 8],
            version: 0.into(),
            uuid: [0; 16],
            size: 0.into(),
            generation: 0.into(),
            tree: BlockPtr::<Tree>::default(),
            alloc: BlockPtr::<AllocList>::default(),
            key_slots: [KeySlot::default(); 64],
            release: BlockPtr::<ReleaseList>::default(),
            padding: [0; BLOCK_SIZE as usize - 3192],
            encrypted_hash: [0; 16],
            hash: 0.into(),
        }
    }
}

impl fmt::Debug for Header {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        let signature = self.signature;
        let version = self.version;
        let uuid = self.uuid;
        let size = self.size;
        let generation = self.generation;
        let tree = self.tree;
        let alloc = self.alloc;
        let release = self.release;
        let hash = self.hash;
        f.debug_struct("Header")
            .field("signature", &signature)
            .field("version", &version)
            .field("uuid", &uuid)
            .field("size", &size)
            .field("generation", &generation)
            .field("tree", &tree)
            .field("alloc", &alloc)
            .field("release", &release)
            .field("hash", &hash)
            .finish()
    }
}

impl Deref for Header {
    type Target = [u8];
    fn deref(&self) -> &[u8] {
        unsafe {
            slice::from_raw_parts(self as *const Header as *const u8, mem::size_of::<Header>())
                as &[u8]
        }
    }
}

impl DerefMut for Header {
    fn deref_mut(&mut self) -> &mut [u8] {
        unsafe {
            slice::from_raw_parts_mut(self as *mut Header as *mut u8, mem::size_of::<Header>())
                as &mut [u8]
        }
    }
}

#[test]
fn header_not_valid_test() {
    assert!(!Header::default().valid());
}

#[test]
fn header_size_test() {
    assert_eq!(mem::size_of::<Header>(), BLOCK_SIZE as usize);
}

#[test]
fn header_hash_test() {
    let mut header = Header::default();
    assert_eq!(header.create_hash(), 0xe81ffcb86026ff96);
    header.update_hash(None);
    assert_eq!(u64::from(header.hash), 0xe81ffcb86026ff96);
    assert_eq!(
        header.encrypted_hash,
        [0x96, 0xff, 0x26, 0x60, 0xb8, 0xfc, 0x1f, 0xe8, 0, 0, 0, 0, 0, 0, 0, 0]
    );
}

#[cfg(feature = "std")]
#[test]
fn header_valid_test() {
    assert!(Header::new(0).valid());
}

#[test]
fn header_fields_little_endian_fixture() {
    let mut header = Header::default();
    let version_at = mem::offset_of!(Header, version);
    let size_at = mem::offset_of!(Header, size);
    let generation_at = mem::offset_of!(Header, generation);
    let hash_at = mem::offset_of!(Header, hash);

    // Decode literal little-endian bytes through the accessors.
    header[version_at..version_at + 8]
        .copy_from_slice(&[0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08]);
    header[size_at..size_at + 8].copy_from_slice(&[0x11, 0x12, 0x13, 0x14, 0x15, 0x16, 0x17, 0x18]);
    header[generation_at..generation_at + 8]
        .copy_from_slice(&[0x21, 0x22, 0x23, 0x24, 0x25, 0x26, 0x27, 0x28]);
    header[hash_at..hash_at + 8].copy_from_slice(&[0x96, 0xff, 0x26, 0x60, 0xb8, 0xfc, 0x1f, 0xe8]);

    assert_eq!(u64::from(header.version), 0x0807_0605_0403_0201);
    assert_eq!(header.size(), 0x1817_1615_1413_1211);
    assert_eq!(header.generation(), 0x2827_2625_2423_2221);
    assert_eq!(u64::from(header.hash), 0xe81f_fcb8_6026_ff96);

    // Encode through the fields and check the same little-endian bytes.
    header.version = 0x0807_0605_0403_0201u64.into();
    header.size = 0x1817_1615_1413_1211u64.into();
    header.generation = 0x2827_2625_2423_2221u64.into();
    header.hash = 0xe81f_fcb8_6026_ff96u64.into();
    assert_eq!(
        &header[version_at..version_at + 8],
        &[0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08]
    );
    assert_eq!(
        &header[size_at..size_at + 8],
        &[0x11, 0x12, 0x13, 0x14, 0x15, 0x16, 0x17, 0x18]
    );
    assert_eq!(
        &header[generation_at..generation_at + 8],
        &[0x21, 0x22, 0x23, 0x24, 0x25, 0x26, 0x27, 0x28]
    );
    assert_eq!(
        &header[hash_at..hash_at + 8],
        &[0x96, 0xff, 0x26, 0x60, 0xb8, 0xfc, 0x1f, 0xe8]
    );
}
