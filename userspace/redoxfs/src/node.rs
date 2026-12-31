use core::{fmt, mem, ops, slice};
use simple_endian::LittleEndian;

use crate::{BlockLevel, BlockList, BlockPtr, BlockTrait, RecordRaw, BLOCK_SIZE, RECORD_LEVEL};

bitflags::bitflags! {
    pub struct NodeFlags: u32 {
        const INLINE_DATA = 0x1;
    }
}

/// An index into a [`Node`]'s block table.
pub enum NodeLevel {
    L0(usize),
    L1(usize, usize),
    L2(usize, usize, usize),
    L3(usize, usize, usize, usize),
    L4(usize, usize, usize, usize, usize),
}

impl NodeLevel {
    // Warning: this uses constant record offsets, make sure to sync with Node

    /// Return the [`NodeLevel`] of the record with the given index.
    /// - the first 128 are level 0,
    /// - the next 64*256 are level 1,
    /// - ...and so on.
    pub fn new(mut record_offset: u64) -> Option<Self> {
        // 1 << 8 = 256, this is the number of entries in a BlockList
        const SHIFT: u64 = 8;
        const NUM: u64 = 1 << SHIFT;
        const MASK: u64 = NUM - 1;

        const L0: u64 = 128;
        if record_offset < L0 {
            return Some(Self::L0((record_offset & MASK) as usize));
        } else {
            record_offset -= L0;
        }

        const L1: u64 = 64 * NUM;
        if record_offset < L1 {
            return Some(Self::L1(
                ((record_offset >> SHIFT) & MASK) as usize,
                (record_offset & MASK) as usize,
            ));
        } else {
            record_offset -= L1;
        }

        const L2: u64 = 32 * NUM * NUM;
        if record_offset < L2 {
            return Some(Self::L2(
                ((record_offset >> (2 * SHIFT)) & MASK) as usize,
                ((record_offset >> SHIFT) & MASK) as usize,
                (record_offset & MASK) as usize,
            ));
        } else {
            record_offset -= L2;
        }

        const L3: u64 = 16 * NUM * NUM * NUM;
        if record_offset < L3 {
            return Some(Self::L3(
                ((record_offset >> (3 * SHIFT)) & MASK) as usize,
                ((record_offset >> (2 * SHIFT)) & MASK) as usize,
                ((record_offset >> SHIFT) & MASK) as usize,
                (record_offset & MASK) as usize,
            ));
        } else {
            record_offset -= L3;
        }

        const L4: u64 = 12 * NUM * NUM * NUM * NUM;
        if record_offset < L4 {
            Some(Self::L4(
                ((record_offset >> (4 * SHIFT)) & MASK) as usize,
                ((record_offset >> (3 * SHIFT)) & MASK) as usize,
                ((record_offset >> (2 * SHIFT)) & MASK) as usize,
                ((record_offset >> SHIFT) & MASK) as usize,
                (record_offset & MASK) as usize,
            ))
        } else {
            None
        }
    }
}

type BlockListL1 = BlockList<RecordRaw>;
type BlockListL2 = BlockList<BlockListL1>;
type BlockListL3 = BlockList<BlockListL2>;
type BlockListL4 = BlockList<BlockListL3>;

#[repr(C, packed)]
pub struct NodeLevelData {
    /// The first 128 blocks of this file.
    ///
    /// Total size: 128 * RECORD_SIZE (16 MiB, 128 KiB each)
    pub level0: [BlockPtr<RecordRaw>; 128],

    /// The next 64 * 256 blocks of this file,
    /// stored behind 64 level one tables.
    ///
    /// Total size: 64 * 256 * RECORD_SIZE (2 GiB, 32 MiB each)
    pub level1: [BlockPtr<BlockListL1>; 64],

    /// The next 32 * 256 * 256 blocks of this file,
    /// stored behind 32 level two tables.
    /// Each level two table points to 256 level one tables.
    ///
    /// Total size: 32 * 256 * 256 * RECORD_SIZE (256 GiB, 8 GiB each)
    pub level2: [BlockPtr<BlockListL2>; 32],

    /// The next 16 * 256 * 256 * 256 blocks of this file,
    /// stored behind 16 level three tables.
    ///
    /// Total size: 16 * 256 * 256 * 256 * RECORD_SIZE (32 TiB, 2 TiB each)
    pub level3: [BlockPtr<BlockListL3>; 16],

    /// The next 8 * 256 * 256 * 256 * 256 blocks of this file,
    /// stored behind 8 level four tables.
    ///
    /// Total size: 8 * 256 * 256 * 256 * 256 * RECORD_SIZE (4 PiB, 512 TiB each)
    pub level4: [BlockPtr<BlockListL4>; 8],
}

impl Default for NodeLevelData {
    fn default() -> Self {
        Self {
            level0: [BlockPtr::default(); 128],
            level1: [BlockPtr::default(); 64],
            level2: [BlockPtr::default(); 32],
            level3: [BlockPtr::default(); 16],
            level4: [BlockPtr::default(); 8],
        }
    }
}

/// A file/folder node
#[repr(C, packed)]
pub struct Node {
    /// This node's type & permissions.
    /// - four most significant bits are the node's type
    /// - next four bits are permissions for the node's user
    /// - next four bits are permissions for the node's group
    /// - four least significant bits are permissions for everyone else
    pub mode: LittleEndian<u16>,

    /// The uid that owns this file
    pub uid: LittleEndian<u32>,

    /// The gid that owns this file
    pub gid: LittleEndian<u32>,

    /// The number of hard links to this file
    pub links: LittleEndian<u32>,

    /// The length of this file, in bytes
    pub size: LittleEndian<u64>,
    /// The disk usage of this file, in blocks
    pub blocks: LittleEndian<u64>,

    /// Creation time
    pub ctime: LittleEndian<u64>,
    pub ctime_nsec: LittleEndian<u32>,

    /// Modification time
    pub mtime: LittleEndian<u64>,
    pub mtime_nsec: LittleEndian<u32>,

    /// Access time
    pub atime: LittleEndian<u64>,
    pub atime_nsec: LittleEndian<u32>,

    /// Record level
    pub record_level: LittleEndian<u32>,

    /// Flags
    pub flags: LittleEndian<u32>,

    /// Padding
    pub padding: [u8; BLOCK_SIZE as usize - 4042],

    /// Level data, should not be used directly so inline data can be supported
    pub(crate) level_data: NodeLevelData,
}

unsafe impl BlockTrait for Node {
    fn empty(level: BlockLevel) -> Option<Self> {
        if level.0 == 0 {
            Some(Self::default())
        } else {
            None
        }
    }
}

impl Default for Node {
    fn default() -> Self {
        Self {
            mode: 0.into(),
            uid: 0.into(),
            gid: 0.into(),
            links: 0.into(),
            size: 0.into(),
            // This node counts as a block
            blocks: 1.into(),
            ctime: 0.into(),
            ctime_nsec: 0.into(),
            mtime: 0.into(),
            mtime_nsec: 0.into(),
            atime: 0.into(),
            atime_nsec: 0.into(),
            record_level: 0.into(),
            flags: 0.into(),
            padding: [0; BLOCK_SIZE as usize - 4042],
            level_data: NodeLevelData::default(),
        }
    }
}

impl Node {
    pub const MODE_TYPE: u16 = 0xF000;
    pub const MODE_FILE: u16 = 0x8000;
    pub const MODE_DIR: u16 = 0x4000;
    pub const MODE_SYMLINK: u16 = 0xA000;
    pub const MODE_SOCK: u16 = 0xC000;

    /// Mask for node permission bits
    pub const MODE_PERM: u16 = 0x0FFF;
    pub const MODE_EXEC: u16 = 0o1;
    pub const MODE_WRITE: u16 = 0o2;
    pub const MODE_READ: u16 = 0o4;

    /// Create a new, empty node with the given metadata
    pub fn new(mode: u16, uid: u32, gid: u32, ctime: u64, ctime_nsec: u32) -> Self {
        Self {
            mode: mode.into(),
            uid: uid.into(),
            gid: gid.into(),
            links: 0.into(),
            ctime: ctime.into(),
            ctime_nsec: ctime_nsec.into(),
            mtime: ctime.into(),
            mtime_nsec: ctime_nsec.into(),
            atime: ctime.into(),
            atime_nsec: ctime_nsec.into(),
            record_level: if mode & Self::MODE_TYPE == Self::MODE_FILE {
                // Files take on record level
                RECORD_LEVEL as u32
            } else {
                // Folders do not
                0
            }
            .into(),
            flags: if mode & Self::MODE_TYPE == Self::MODE_DIR {
                // Directories must not use inline data (until h-tree supports it)
                NodeFlags::empty()
            } else {
                NodeFlags::INLINE_DATA
            }
            .bits()
            .into(),
            ..Default::default()
        }
    }

    /// This node's type & permissions.
    /// - four most significant bits are the node's type
    /// - next four bits are permissions for the node's user
    /// - next four bits are permissions for the node's group
    /// - four least significant bits are permissions for everyone else
    pub fn mode(&self) -> u16 {
        u16::from(self.mode)
    }

    /// The uid that owns this file
    pub fn uid(&self) -> u32 {
        u32::from(self.uid)
    }

    /// The gid that owns this file
    pub fn gid(&self) -> u32 {
        u32::from(self.gid)
    }

    /// The number of links to this file
    /// (directory entries, symlinks, etc)
    pub fn links(&self) -> u32 {
        u32::from(self.links)
    }

    /// The length of this file, in bytes.
    pub fn size(&self) -> u64 {
        u64::from(self.size)
    }

    /// The disk usage of this file, in blocks.
    pub fn blocks(&self) -> u64 {
        u64::from(self.blocks)
    }

    pub fn ctime(&self) -> (u64, u32) {
        (u64::from(self.ctime), u32::from(self.ctime_nsec))
    }

    pub fn mtime(&self) -> (u64, u32) {
        (u64::from(self.mtime), u32::from(self.mtime_nsec))
    }

    pub fn atime(&self) -> (u64, u32) {
        (u64::from(self.atime), u32::from(self.atime_nsec))
    }

    pub fn record_level(&self) -> BlockLevel {
        BlockLevel(u32::from(self.record_level) as usize)
    }

    pub fn flags(&self) -> NodeFlags {
        NodeFlags::from_bits_retain(u32::from(self.flags))
    }

    pub fn set_mode(&mut self, mode: u16) {
        self.mode = mode.into();
    }

    pub fn set_uid(&mut self, uid: u32) {
        self.uid = uid.into();
    }

    pub fn set_gid(&mut self, gid: u32) {
        self.gid = gid.into();
    }

    pub fn set_links(&mut self, links: u32) {
        self.links = links.into();
    }

    pub fn set_size(&mut self, size: u64) {
        self.size = size.into();
    }

    pub fn set_blocks(&mut self, blocks: u64) {
        self.blocks = blocks.into();
    }

    pub fn set_mtime(&mut self, mtime: u64, mtime_nsec: u32) {
        self.mtime = mtime.into();
        self.mtime_nsec = mtime_nsec.into();
    }

    pub fn set_atime(&mut self, atime: u64, atime_nsec: u32) {
        self.atime = atime.into();
        self.atime_nsec = atime_nsec.into();
    }

    pub fn set_flags(&mut self, flags: NodeFlags) {
        self.flags = flags.bits().into();
    }

    pub fn has_inline_data(&self) -> bool {
        self.flags().contains(NodeFlags::INLINE_DATA)
    }

    pub fn inline_data(&self) -> Option<&[u8]> {
        if self.has_inline_data() {
            Some(unsafe {
                slice::from_raw_parts(
                    &self.level_data as *const NodeLevelData as *const u8,
                    mem::size_of::<NodeLevelData>(),
                )
            })
        } else {
            None
        }
    }

    pub fn inline_data_mut(&mut self) -> Option<&mut [u8]> {
        if self.has_inline_data() {
            Some(unsafe {
                slice::from_raw_parts_mut(
                    &mut self.level_data as *mut NodeLevelData as *mut u8,
                    mem::size_of::<NodeLevelData>(),
                )
            })
        } else {
            None
        }
    }

    pub fn level_data(&self) -> Option<&NodeLevelData> {
        if !self.has_inline_data() {
            Some(&self.level_data)
        } else {
            None
        }
    }

    pub fn level_data_mut(&mut self) -> Option<&mut NodeLevelData> {
        if !self.has_inline_data() {
            Some(&mut self.level_data)
        } else {
            None
        }
    }

    pub fn is_dir(&self) -> bool {
        self.mode() & Self::MODE_TYPE == Self::MODE_DIR
    }

    pub fn is_file(&self) -> bool {
        self.mode() & Self::MODE_TYPE == Self::MODE_FILE
    }

    pub fn is_symlink(&self) -> bool {
        self.mode() & Self::MODE_TYPE == Self::MODE_SYMLINK
    }

    pub fn is_sock(&self) -> bool {
        self.mode() & Self::MODE_SOCK == Self::MODE_SOCK
    }

    /// Tests if UID is the owner of that file, only true when uid=0 or when the UID stored in metadata is equal to the UID you supply
    pub fn owner(&self, uid: u32) -> bool {
        uid == 0 || self.uid() == uid
    }

    /// Tests if the current user has enough permissions to view the file, op is the operation,
    /// like read and write, these modes are MODE_EXEC, MODE_READ, and MODE_WRITE
    pub fn permission(&self, uid: u32, gid: u32, op: u16) -> bool {
        let mut perm = self.mode() & 0o7;
        if self.uid() == uid {
            // If self.mode is 101100110, >> 6 would be 000000101
            // 0o7 is octal for 111, or, when expanded to 9 digits is 000000111
            perm |= (self.mode() >> 6) & 0o7;
            // Since we erased the GID and OTHER bits when >>6'ing, |= will keep those bits in place.
        }
        if self.gid() == gid || gid == 0 {
            perm |= (self.mode() >> 3) & 0o7;
        }
        if uid == 0 {
            //set the `other` bits to 111
            perm |= 0o7;
        }
        perm & op == op
    }
}

impl fmt::Debug for Node {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        let mode = self.mode;
        let uid = self.uid;
        let gid = self.gid;
        let links = self.links;
        let size = self.size;
        let blocks = self.blocks;
        let ctime = self.ctime;
        let ctime_nsec = self.ctime_nsec;
        let mtime = self.mtime;
        let mtime_nsec = self.mtime_nsec;
        let atime = self.atime;
        let atime_nsec = self.atime_nsec;
        f.debug_struct("Node")
            .field("mode", &mode)
            .field("uid", &uid)
            .field("gid", &gid)
            .field("links", &links)
            .field("size", &size)
            .field("blocks", &blocks)
            .field("ctime", &ctime)
            .field("ctime_nsec", &ctime_nsec)
            .field("mtime", &mtime)
            .field("mtime_nsec", &mtime_nsec)
            .field("atime", &atime)
            .field("atime_nsec", &atime_nsec)
            //TODO: level0/1/2/3
            .finish()
    }
}

impl ops::Deref for Node {
    type Target = [u8];
    fn deref(&self) -> &[u8] {
        unsafe {
            slice::from_raw_parts(self as *const Node as *const u8, mem::size_of::<Node>())
                as &[u8]
        }
    }
}

impl ops::DerefMut for Node {
    fn deref_mut(&mut self) -> &mut [u8] {
        unsafe {
            slice::from_raw_parts_mut(self as *mut Node as *mut u8, mem::size_of::<Node>())
                as &mut [u8]
        }
    }
}

#[test]
fn node_size_test() {
    assert_eq!(mem::size_of::<Node>(), crate::BLOCK_SIZE as usize);
}

#[test]
fn node_fields_little_endian_fixture() {
    fn write_at(node: &mut Node, offset: usize, bytes: &[u8]) {
        node[offset..offset + bytes.len()].copy_from_slice(bytes);
    }

    let mut node = Node::default();
    write_at(&mut node, mem::offset_of!(Node, mode), &[0x34, 0x12]);
    write_at(
        &mut node,
        mem::offset_of!(Node, uid),
        &[0x01, 0x02, 0x03, 0x04],
    );
    write_at(
        &mut node,
        mem::offset_of!(Node, gid),
        &[0x05, 0x06, 0x07, 0x08],
    );
    write_at(
        &mut node,
        mem::offset_of!(Node, links),
        &[0x09, 0x0a, 0x0b, 0x0c],
    );
    write_at(
        &mut node,
        mem::offset_of!(Node, size),
        &[0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08],
    );
    write_at(
        &mut node,
        mem::offset_of!(Node, blocks),
        &[0x11, 0x12, 0x13, 0x14, 0x15, 0x16, 0x17, 0x18],
    );
    write_at(
        &mut node,
        mem::offset_of!(Node, ctime),
        &[0x21, 0x22, 0x23, 0x24, 0x25, 0x26, 0x27, 0x28],
    );
    write_at(
        &mut node,
        mem::offset_of!(Node, ctime_nsec),
        &[0x31, 0x32, 0x33, 0x34],
    );
    write_at(
        &mut node,
        mem::offset_of!(Node, mtime),
        &[0x41, 0x42, 0x43, 0x44, 0x45, 0x46, 0x47, 0x48],
    );
    write_at(
        &mut node,
        mem::offset_of!(Node, mtime_nsec),
        &[0x51, 0x52, 0x53, 0x54],
    );
    write_at(
        &mut node,
        mem::offset_of!(Node, atime),
        &[0x61, 0x62, 0x63, 0x64, 0x65, 0x66, 0x67, 0x68],
    );
    write_at(
        &mut node,
        mem::offset_of!(Node, atime_nsec),
        &[0x71, 0x72, 0x73, 0x74],
    );
    write_at(
        &mut node,
        mem::offset_of!(Node, record_level),
        &[0x05, 0x00, 0x00, 0x00],
    );
    write_at(
        &mut node,
        mem::offset_of!(Node, flags),
        &[0x01, 0x00, 0x00, 0x00],
    );

    assert_eq!(node.mode(), 0x1234);
    assert_eq!(node.uid(), 0x0403_0201);
    assert_eq!(node.gid(), 0x0807_0605);
    assert_eq!(node.links(), 0x0c0b_0a09);
    assert_eq!(node.size(), 0x0807_0605_0403_0201);
    assert_eq!(node.blocks(), 0x1817_1615_1413_1211);
    assert_eq!(node.ctime(), (0x2827_2625_2423_2221, 0x3433_3231));
    assert_eq!(node.mtime(), (0x4847_4645_4443_4241, 0x5453_5251));
    assert_eq!(node.atime(), (0x6867_6665_6463_6261, 0x7473_7271));
    assert_eq!(node.record_level().0, 5);
    assert_eq!(node.flags().bits(), 1);

    // Encode through the fields and check the same little-endian bytes.
    let encoded = Node {
        mode: 0x1234u16.into(),
        uid: 0x0403_0201u32.into(),
        gid: 0x0807_0605u32.into(),
        links: 0x0c0b_0a09u32.into(),
        size: 0x0807_0605_0403_0201u64.into(),
        blocks: 0x1817_1615_1413_1211u64.into(),
        ctime: 0x2827_2625_2423_2221u64.into(),
        ctime_nsec: 0x3433_3231u32.into(),
        mtime: 0x4847_4645_4443_4241u64.into(),
        mtime_nsec: 0x5453_5251u32.into(),
        atime: 0x6867_6665_6463_6261u64.into(),
        atime_nsec: 0x7473_7271u32.into(),
        record_level: 0x0000_0005u32.into(),
        flags: 0x0000_0001u32.into(),
        ..Default::default()
    };

    let mut expected = Node::default();
    write_at(&mut expected, mem::offset_of!(Node, mode), &[0x34, 0x12]);
    write_at(
        &mut expected,
        mem::offset_of!(Node, uid),
        &[0x01, 0x02, 0x03, 0x04],
    );
    write_at(
        &mut expected,
        mem::offset_of!(Node, gid),
        &[0x05, 0x06, 0x07, 0x08],
    );
    write_at(
        &mut expected,
        mem::offset_of!(Node, links),
        &[0x09, 0x0a, 0x0b, 0x0c],
    );
    write_at(
        &mut expected,
        mem::offset_of!(Node, size),
        &[0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08],
    );
    write_at(
        &mut expected,
        mem::offset_of!(Node, blocks),
        &[0x11, 0x12, 0x13, 0x14, 0x15, 0x16, 0x17, 0x18],
    );
    write_at(
        &mut expected,
        mem::offset_of!(Node, ctime),
        &[0x21, 0x22, 0x23, 0x24, 0x25, 0x26, 0x27, 0x28],
    );
    write_at(
        &mut expected,
        mem::offset_of!(Node, ctime_nsec),
        &[0x31, 0x32, 0x33, 0x34],
    );
    write_at(
        &mut expected,
        mem::offset_of!(Node, mtime),
        &[0x41, 0x42, 0x43, 0x44, 0x45, 0x46, 0x47, 0x48],
    );
    write_at(
        &mut expected,
        mem::offset_of!(Node, mtime_nsec),
        &[0x51, 0x52, 0x53, 0x54],
    );
    write_at(
        &mut expected,
        mem::offset_of!(Node, atime),
        &[0x61, 0x62, 0x63, 0x64, 0x65, 0x66, 0x67, 0x68],
    );
    write_at(
        &mut expected,
        mem::offset_of!(Node, atime_nsec),
        &[0x71, 0x72, 0x73, 0x74],
    );
    write_at(
        &mut expected,
        mem::offset_of!(Node, record_level),
        &[0x05, 0x00, 0x00, 0x00],
    );
    write_at(
        &mut expected,
        mem::offset_of!(Node, flags),
        &[0x01, 0x00, 0x00, 0x00],
    );
    let fields_len = mem::offset_of!(Node, flags) + mem::size_of::<u32>();
    assert_eq!(&encoded[..fields_len], &expected[..fields_len]);
}

#[test]
fn node_inline_data_test() {
    let mut node = Node::default();
    assert!(!node.has_inline_data());
    assert!(node.inline_data().is_none());
    assert!(node.inline_data_mut().is_none());
    assert!(node.level_data().is_some());
    assert!(node.level_data_mut().is_some());

    node.set_flags(NodeFlags::INLINE_DATA);
    assert!(node.has_inline_data());
    assert!(node.level_data().is_none());
    assert!(node.level_data_mut().is_none());

    let node_addr = &node as *const Node as usize;
    let meta_size = 128;
    {
        let inline_data = node.inline_data().unwrap();
        let inline_data_addr = inline_data.as_ptr() as usize;
        assert_eq!(node_addr + meta_size, inline_data_addr);
        assert_eq!(inline_data.len(), (crate::BLOCK_SIZE as usize) - meta_size);
    }
    {
        let inline_data = node.inline_data_mut().unwrap();
        let inline_data_addr = inline_data.as_ptr() as usize;
        assert_eq!(node_addr + meta_size, inline_data_addr);
        assert_eq!(inline_data.len(), (crate::BLOCK_SIZE as usize) - meta_size);
    }
}

#[cfg(kani)]
#[kani::proof]
fn check_node_level() {
    let offset = kani::any();
    NodeLevel::new(offset);
}

#[cfg(kani)]
#[kani::proof]
fn check_node_perms() {
    let mode = 0o750;

    let uid = kani::any();
    let gid = kani::any();

    let ctime = kani::any();
    let ctime_nsec = kani::any();

    let node = Node::new(mode, uid, gid, ctime, ctime_nsec);

    let root_uid = 0;
    let root_gid = 0;

    let other_uid = kani::any();
    kani::assume(other_uid != uid);
    kani::assume(other_uid != root_uid);
    let other_gid = kani::any();
    kani::assume(other_gid != gid);
    kani::assume(other_gid != root_gid);

    assert!(node.owner(uid));
    assert!(node.permission(uid, gid, 0o7));
    assert!(node.permission(uid, gid, 0o5));
    assert!(node.permission(uid, other_gid, 0o7));
    assert!(node.permission(uid, other_gid, 0o5));
    assert!(!node.permission(other_uid, gid, 0o7));
    assert!(node.permission(other_uid, gid, 0o5));

    assert!(node.owner(root_uid));
    assert!(node.permission(root_uid, root_gid, 0o7));
    assert!(node.permission(root_uid, root_gid, 0o5));
    assert!(node.permission(root_uid, other_gid, 0o7));
    assert!(node.permission(root_uid, other_gid, 0o5));
    assert!(!node.permission(other_uid, root_gid, 0o7));
    assert!(node.permission(other_uid, root_gid, 0o5));

    assert!(!node.owner(other_uid));
    assert!(!node.permission(other_uid, other_gid, 0o7));
    assert!(!node.permission(other_uid, other_gid, 0o5));
}
