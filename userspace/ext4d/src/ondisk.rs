//! The on-disk records the file system reads and writes whole: extent tree headers and
//! entries, directory entry headers and checksum tails, and group descriptors. Lookup,
//! journal mapping and the writable path all share these definitions.
//!
//! Each record is declared once, as a native struct with `#[derive(Endianize)]`
//! (`simple_endian`), which generates its little-endian `…Wire` twin; [`Record::read`] and
//! the record's encoder convert between the two at the byte boundary, so no field is put
//! together from bytes by hand. Fields that are split into a low and a high half on disk
//! stay split here, as the format has them; the callers join them.
//!
//! # Specification
//!
//! "Ext4 Disk Layout" on the ext4 wiki: "Extent Tree" (`ext4_extent_header`,
//! `ext4_extent_idx`, `ext4_extent`, `ext4_extent_tail`), "Directory Entries" (`ext4_dir_entry_2`,
//! `ext4_dir_entry_tail`) and "Block Group Descriptors" (`ext4_group_desc`, whose second
//! 32 bytes exist with 64-byte descriptors). Every record's size is checked when this module
//! compiles. No code here comes from the Linux kernel or from e2fsprogs.

use simple_endian::Endianize;

/// A fixed-size little-endian record in a block.
pub(crate) trait Record: Sized {
    /// Its length on disk in bytes.
    const SIZE: usize;

    /// Reads the record at the start of `bytes`.
    ///
    /// # Panics
    ///
    /// If `bytes` is shorter than [`Self::SIZE`]; callers check the bounds first, as a
    /// malformed block must be refused with an error of its own.
    fn read(bytes: &[u8]) -> Self;

    /// Writes the record at the start of `bytes`.
    ///
    /// # Panics
    ///
    /// If `bytes` is shorter than [`Self::SIZE`].
    #[cfg(any(feature = "write", test))]
    fn write(self, bytes: &mut [u8]);
}

/// Implements [`Record`] for `$native`, whose wire type is `$wire`, `$size` bytes long.
macro_rules! record {
    (
        $(#[$meta:meta])*
        $native:ident, $wire:ident, $size:expr, { $($field:ident),* $(,)? }
    ) => {
        $(#[$meta])*
        impl Record for $native {
            const SIZE: usize = $size;

            fn read(bytes: &[u8]) -> Self {
                assert!(
                    bytes.len() >= $size,
                    "a record past the end of its block"
                );
                let bytes = &bytes[..$size];
                $wire {
                    $($field: $crate::wire::Field::read(
                        &bytes[core::mem::offset_of!($wire, $field)..],
                    )
                    .expect("the length was checked and every field fits the record"),)*
                }
                .into()
            }

            #[cfg(any(feature = "write", test))]
            fn write(self, bytes: &mut [u8]) {
                assert!(
                    bytes.len() >= $size,
                    "a record past the end of its block"
                );
                let wire: $wire = self.into();
                let mut sink = $crate::wire::Sink {
                    bytes: &mut bytes[..$size],
                    at: 0,
                };
                $($crate::wire::Field::write(&wire.$field, &mut sink);)*
                assert_eq!(sink.at, $size);
            }
        }
        $(#[$meta])*
        const _: () = assert!(core::mem::size_of::<$wire>() == $size);
    };
}

/// `ext4_extent_header`: the 12 bytes at the start of every extent tree node.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Endianize)]
#[endian(le)]
#[repr(C)]
pub(crate) struct ExtentHeader {
    /// `eh_magic`, `0xF30A`.
    pub(crate) magic: u16,
    /// `eh_entries`: the entries in use.
    pub(crate) entries: u16,
    /// `eh_max`: the entries the node has room for.
    pub(crate) max: u16,
    /// `eh_depth`: 0 for a leaf.
    pub(crate) depth: u16,
    /// `eh_generation`, unused.
    pub(crate) generation: u32,
}
record!(ExtentHeader, ExtentHeaderWire, 12, {
    magic, entries, max, depth, generation
});

/// `ext4_extent`: a leaf entry.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Endianize)]
#[endian(le)]
#[repr(C)]
pub(crate) struct ExtentLeaf {
    /// `ee_block`: the first file block it maps.
    pub(crate) block: u32,
    /// `ee_len`: its length, plus 32768 when unwritten.
    pub(crate) len: u16,
    /// `ee_start_hi`: the high 16 bits of its first volume block.
    pub(crate) start_hi: u16,
    /// `ee_start_lo`: the low 32 bits.
    pub(crate) start_lo: u32,
}
record!(ExtentLeaf, ExtentLeafWire, 12, {
    block, len, start_hi, start_lo
});

/// `ext4_extent_idx`: an index entry, naming the node below.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Endianize)]
#[endian(le)]
#[repr(C)]
pub(crate) struct ExtentIndex {
    /// `ei_block`: the first file block the child covers.
    pub(crate) block: u32,
    /// `ei_leaf_lo`: the low 32 bits of the child's volume block.
    pub(crate) leaf_lo: u32,
    /// `ei_leaf_hi`: the high 16 bits.
    pub(crate) leaf_hi: u16,
    /// `ei_unused`.
    pub(crate) unused: u16,
}
record!(ExtentIndex, ExtentIndexWire, 12, {
    block, leaf_lo, leaf_hi, unused
});

/// `ext4_extent_tail`: the checksum after a node block's last possible entry
/// (`metadata_csum`).
#[cfg(any(feature = "write", test))]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Endianize)]
#[endian(le)]
#[repr(C)]
pub(crate) struct ExtentTail {
    /// `et_checksum`.
    pub(crate) checksum: u32,
}
record!(
    #[cfg(any(feature = "write", test))]
    ExtentTail,
    ExtentTailWire,
    4,
    { checksum }
);

/// The 8-byte header of `ext4_dir_entry_2`, before the name. Without the `filetype` feature
/// `name_len` and `file_type` are one 16-bit name length (`ext4_dir_entry`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Endianize)]
#[endian(le)]
#[repr(C)]
pub(crate) struct DirEntry {
    /// `inode`: 0 for an unused entry.
    pub(crate) inode: u32,
    /// `rec_len`: the entry's length, as stored (see `crate::lookup::rec_len`).
    pub(crate) rec_len: u16,
    /// `name_len`.
    pub(crate) name_len: u8,
    /// `file_type`, or the high byte of the name length without `filetype`.
    pub(crate) file_type: u8,
}
record!(DirEntry, DirEntryWire, 8, {
    inode, rec_len, name_len, file_type
});

/// `ext4_dir_entry_tail`: the 12 bytes ending a directory block with `metadata_csum`.
#[cfg(any(feature = "write", test))]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Endianize)]
#[endian(le)]
#[repr(C)]
pub(crate) struct DirTail {
    /// `det_reserved_zero1`: 0, an unused entry's inode.
    pub(crate) zero_inode: u32,
    /// `det_rec_len`: 12.
    pub(crate) rec_len: u16,
    /// `det_reserved_zero2`: 0, a name length.
    pub(crate) zero_name_len: u8,
    /// `det_reserved_ft`: `0xDE`.
    pub(crate) file_type: u8,
    /// `det_checksum`.
    pub(crate) checksum: u32,
}
record!(
    #[cfg(any(feature = "write", test))]
    DirTail, DirTailWire, 12, {
    zero_inode, rec_len, zero_name_len, file_type, checksum
}
);

/// The first 32 bytes of `ext4_group_desc`, all a 32-byte descriptor has.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Endianize)]
#[endian(le)]
#[repr(C)]
pub(crate) struct GroupDescLo {
    /// `bg_block_bitmap_lo`.
    pub(crate) block_bitmap: u32,
    /// `bg_inode_bitmap_lo`.
    pub(crate) inode_bitmap: u32,
    /// `bg_inode_table_lo`.
    pub(crate) inode_table: u32,
    /// `bg_free_blocks_count_lo`.
    pub(crate) free_blocks: u16,
    /// `bg_free_inodes_count_lo`.
    pub(crate) free_inodes: u16,
    /// `bg_used_dirs_count_lo`.
    pub(crate) used_dirs: u16,
    /// `bg_flags`.
    pub(crate) flags: u16,
    /// `bg_exclude_bitmap_lo`.
    pub(crate) exclude_bitmap: u32,
    /// `bg_block_bitmap_csum_lo`.
    pub(crate) block_bitmap_csum: u16,
    /// `bg_inode_bitmap_csum_lo`.
    pub(crate) inode_bitmap_csum: u16,
    /// `bg_itable_unused_lo`.
    pub(crate) itable_unused: u16,
    /// `bg_checksum`.
    pub(crate) checksum: u16,
}
record!(GroupDescLo, GroupDescLoWire, 32, {
    block_bitmap, inode_bitmap, inode_table, free_blocks, free_inodes, used_dirs, flags,
    exclude_bitmap, block_bitmap_csum, inode_bitmap_csum, itable_unused, checksum,
});

/// The second 32 bytes of a 64-byte `ext4_group_desc`: the high halves.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Endianize)]
#[endian(le)]
#[repr(C)]
pub(crate) struct GroupDescHi {
    /// `bg_block_bitmap_hi`.
    pub(crate) block_bitmap: u32,
    /// `bg_inode_bitmap_hi`.
    pub(crate) inode_bitmap: u32,
    /// `bg_inode_table_hi`.
    pub(crate) inode_table: u32,
    /// `bg_free_blocks_count_hi`.
    pub(crate) free_blocks: u16,
    /// `bg_free_inodes_count_hi`.
    pub(crate) free_inodes: u16,
    /// `bg_used_dirs_count_hi`.
    pub(crate) used_dirs: u16,
    /// `bg_itable_unused_hi`.
    pub(crate) itable_unused: u16,
    /// `bg_exclude_bitmap_hi`.
    pub(crate) exclude_bitmap: u32,
    /// `bg_block_bitmap_csum_hi`.
    pub(crate) block_bitmap_csum: u16,
    /// `bg_inode_bitmap_csum_hi`.
    pub(crate) inode_bitmap_csum: u16,
    /// `bg_reserved`.
    pub(crate) reserved: u32,
}
record!(GroupDescHi, GroupDescHiWire, 32, {
    block_bitmap, inode_bitmap, inode_table, free_blocks, free_inodes, used_dirs,
    itable_unused, exclude_bitmap, block_bitmap_csum, inode_bitmap_csum, reserved,
});

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn records_are_little_endian_at_their_offsets() {
        let mut bytes = [0u8; 12];
        ExtentLeaf {
            block: 0x0102_0304,
            len: 0x0506,
            start_hi: 0x0708,
            start_lo: 0x090A_0B0C,
        }
        .write(&mut bytes);
        assert_eq!(bytes, [4, 3, 2, 1, 6, 5, 8, 7, 0xC, 0xB, 0xA, 9]);
        assert_eq!(ExtentLeaf::read(&bytes).start_lo, 0x090A_0B0C);
    }

    #[test]
    fn a_group_descriptor_keeps_its_fields_where_the_layout_has_them() {
        // bg_flags at 0x12, bg_checksum at 0x1E; bg_itable_unused_hi at 0x32 and
        // bg_block_bitmap_csum_hi at 0x38 (0x20 into the descriptor).
        let mut desc = [0u8; 64];
        for (i, byte) in desc.iter_mut().enumerate() {
            *byte = i as u8;
        }
        let lo = GroupDescLo::read(&desc);
        assert_eq!(lo.flags, 0x1312);
        assert_eq!(lo.checksum, 0x1F1E);
        let hi = GroupDescHi::read(&desc[32..]);
        assert_eq!(hi.itable_unused, 0x3332);
        assert_eq!(hi.block_bitmap_csum, 0x3938);
        let mut back = [0u8; 64];
        lo.write(&mut back);
        hi.write(&mut back[32..]);
        assert_eq!(back, desc);
    }

    #[test]
    fn extent_header_and_index_pin_the_little_endian_layout() {
        let header_bytes = [
            0x0A, 0xF3, // eh_magic 0xF30A
            0x02, 0x00, // eh_entries 2
            0x04, 0x00, // eh_max 4
            0x01, 0x00, // eh_depth 1
            0x78, 0x56, 0x34, 0x12, // eh_generation 0x12345678
        ];
        let header = ExtentHeader::read(&header_bytes);
        assert_eq!(header.magic, 0xF30A);
        assert_eq!(header.entries, 2);
        assert_eq!(header.max, 4);
        assert_eq!(header.depth, 1);
        assert_eq!(header.generation, 0x1234_5678);
        let mut back = [0u8; 12];
        header.write(&mut back);
        assert_eq!(back, header_bytes);

        let index_bytes = [
            0x00, 0x01, 0x00, 0x00, // ei_block 0x100
            0x78, 0x56, 0x34, 0x12, // ei_leaf_lo 0x12345678
            0xBC, 0x9A, // ei_leaf_hi 0x9ABC
            0x00, 0x00, // ei_unused
        ];
        let index = ExtentIndex::read(&index_bytes);
        assert_eq!(index.block, 0x100);
        assert_eq!(index.leaf_lo, 0x1234_5678);
        assert_eq!(index.leaf_hi, 0x9ABC);
        assert_eq!(index.unused, 0);
        let mut back = [0u8; 12];
        index.write(&mut back);
        assert_eq!(back, index_bytes);
    }

    #[test]
    fn directory_entries_and_tails_pin_the_little_endian_layout() {
        let entry_bytes = [
            0x0C, 0x00, 0x00, 0x00, // inode 12
            0x14, 0x00, // rec_len 20
            0x09, // name_len 9
            0x01, // file_type 1
        ];
        let entry = DirEntry::read(&entry_bytes);
        assert_eq!(entry.inode, 12);
        assert_eq!(entry.rec_len, 20);
        assert_eq!(entry.name_len, 9);
        assert_eq!(entry.file_type, 1);
        let mut back = [0u8; 8];
        entry.write(&mut back);
        assert_eq!(back, entry_bytes);

        let tail_bytes = [
            0x00, 0x00, 0x00, 0x00, // det_reserved_zero1
            0x0C, 0x00, // det_rec_len 12
            0x00, // det_reserved_zero2
            0xDE, // det_reserved_ft
            0xEF, 0xBE, 0xAD, 0xDE, // det_checksum 0xDEADBEEF
        ];
        let tail = DirTail::read(&tail_bytes);
        assert_eq!(tail.zero_inode, 0);
        assert_eq!(tail.rec_len, 12);
        assert_eq!(tail.zero_name_len, 0);
        assert_eq!(tail.file_type, 0xDE);
        assert_eq!(tail.checksum, 0xDEAD_BEEF);
        let mut back = [0u8; 12];
        tail.write(&mut back);
        assert_eq!(back, tail_bytes);

        let extent_tail_bytes = [0xEF, 0xBE, 0xAD, 0xDE];
        let extent_tail = ExtentTail::read(&extent_tail_bytes);
        assert_eq!(extent_tail.checksum, 0xDEAD_BEEF);
        let mut back = [0u8; 4];
        extent_tail.write(&mut back);
        assert_eq!(back, extent_tail_bytes);
    }

    #[test]
    fn group_descriptors_pin_the_little_endian_layout() {
        let lo_bytes = [
            0x44, 0x33, 0x22, 0x11, // bg_block_bitmap_lo
            0x88, 0x77, 0x66, 0x55, // bg_inode_bitmap_lo
            0xCC, 0xBB, 0xAA, 0x99, // bg_inode_table_lo
            0x34, 0x12, // bg_free_blocks_count_lo
            0x78, 0x56, // bg_free_inodes_count_lo
            0xBC, 0x9A, // bg_used_dirs_count_lo
            0xF0, 0xDE, // bg_flags
            0x04, 0x03, 0x02, 0x01, // bg_exclude_bitmap_lo
            0x06, 0x05, // bg_block_bitmap_csum_lo
            0x08, 0x07, // bg_inode_bitmap_csum_lo
            0x0A, 0x09, // bg_itable_unused_lo
            0x0C, 0x0B, // bg_checksum
        ];
        let lo = GroupDescLo::read(&lo_bytes);
        assert_eq!(lo.block_bitmap, 0x1122_3344);
        assert_eq!(lo.inode_bitmap, 0x5566_7788);
        assert_eq!(lo.inode_table, 0x99AA_BBCC);
        assert_eq!(lo.free_blocks, 0x1234);
        assert_eq!(lo.free_inodes, 0x5678);
        assert_eq!(lo.used_dirs, 0x9ABC);
        assert_eq!(lo.flags, 0xDEF0);
        assert_eq!(lo.exclude_bitmap, 0x0102_0304);
        assert_eq!(lo.block_bitmap_csum, 0x0506);
        assert_eq!(lo.inode_bitmap_csum, 0x0708);
        assert_eq!(lo.itable_unused, 0x090A);
        assert_eq!(lo.checksum, 0x0B0C);
        let mut back = [0u8; 32];
        lo.write(&mut back);
        assert_eq!(back, lo_bytes);

        let hi_bytes = [
            0x11, 0x22, 0x33, 0x44, // bg_block_bitmap_hi
            0x55, 0x66, 0x77, 0x88, // bg_inode_bitmap_hi
            0x99, 0xAA, 0xBB, 0xCC, // bg_inode_table_hi
            0x12, 0x34, // bg_free_blocks_count_hi
            0x56, 0x78, // bg_free_inodes_count_hi
            0x9A, 0xBC, // bg_used_dirs_count_hi
            0xDE, 0xF0, // bg_itable_unused_hi
            0x01, 0x02, 0x03, 0x04, // bg_exclude_bitmap_hi
            0x05, 0x06, // bg_block_bitmap_csum_hi
            0x07, 0x08, // bg_inode_bitmap_csum_hi
            0x09, 0x0A, 0x0B, 0x0C, // bg_reserved
        ];
        let hi = GroupDescHi::read(&hi_bytes);
        assert_eq!(hi.block_bitmap, 0x4433_2211);
        assert_eq!(hi.inode_bitmap, 0x8877_6655);
        assert_eq!(hi.inode_table, 0xCCBB_AA99);
        assert_eq!(hi.free_blocks, 0x3412);
        assert_eq!(hi.free_inodes, 0x7856);
        assert_eq!(hi.used_dirs, 0xBC9A);
        assert_eq!(hi.itable_unused, 0xF0DE);
        assert_eq!(hi.exclude_bitmap, 0x0403_0201);
        assert_eq!(hi.block_bitmap_csum, 0x0605);
        assert_eq!(hi.inode_bitmap_csum, 0x0807);
        assert_eq!(hi.reserved, 0x0C0B_0A09);
        let mut back = [0u8; 32];
        hi.write(&mut back);
        assert_eq!(back, hi_bytes);
    }

    #[test]
    #[should_panic(expected = "past the end")]
    fn a_short_buffer_panics_rather_than_reading_past_it() {
        let _ = DirEntry::read(&[0; 7]);
    }
}
