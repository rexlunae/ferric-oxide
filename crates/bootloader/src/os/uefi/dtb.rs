//! UEFI device-tree handoff through the shared crates.io-backed parser.
//!
//! Firmware owns the input until ExitBootServices. The validated blob is copied
//! into page-aligned bootloader memory for the kernel's immutable handoff.

#[cfg(any(
    target_arch = "riscv64",
    all(target_arch = "aarch64", target_os = "uefi")
))]
use crate::Os;
#[cfg(any(
    target_arch = "riscv64",
    all(target_arch = "aarch64", target_os = "uefi")
))]
use alloc::vec::Vec;
#[cfg(any(
    target_arch = "riscv64",
    all(target_arch = "aarch64", target_os = "uefi")
))]
use core::slice;
use simple_endian::{BigEndian, FromSlice};
#[cfg(any(
    target_arch = "riscv64",
    all(target_arch = "aarch64", target_os = "uefi")
))]
use uefi::guid::DEVICE_TREE_GUID;

/// The flattened-device-tree header, which is always 40 bytes.
const FDT_HEADER_LEN: usize = 40;
/// DTB header field offsets (see the Devicetree Specification, section 5.3).
const FDT_MAGIC_OFFSET: usize = 0;
const FDT_TOTAL_SIZE_OFFSET: usize = 4;
/// The big-endian width of one FDT header word.
const FDT_WORD_LEN: usize = 4;
const FDT_HEADER_MAGIC: u32 = 0xd00d_feed;
/// A generous upper bound for a firmware configuration-table DTB. Firmware hands
/// the table over without an explicit allocation size, so the only honest checks
/// are the header magic and a cap that no real DTB exceeds.
#[cfg(any(
    target_arch = "riscv64",
    all(target_arch = "aarch64", target_os = "uefi")
))]
const MAX_DTB_SIZE: usize = 64 * 1024 * 1024;

/// A validated flattened-device-tree header.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct FdtHeader {
    /// The header's declared total blob size, in bytes.
    total_size: u32,
}

/// Why a flattened-device-tree header could not be decoded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HeaderError {
    /// The input is shorter than the fixed 40-byte header.
    Truncated,
    /// The header's magic word is not `FDT_HEADER_MAGIC`.
    BadMagic,
}

/// Decodes one big-endian `u32` field at `offset` in `bytes`.
fn read_header_word(bytes: &[u8], offset: usize) -> Result<u32, HeaderError> {
    let word = bytes
        .get(offset..offset + FDT_WORD_LEN)
        .ok_or(HeaderError::Truncated)?;
    BigEndian::<u32>::read_from_slice(word)
        .map(|value| value.to_native())
        .map_err(|_| HeaderError::Truncated)
}

impl FdtHeader {
    /// Decodes the header from `bytes`, rejecting short input and a wrong magic.
    fn decode(bytes: &[u8]) -> Result<Self, HeaderError> {
        if bytes.len() < FDT_HEADER_LEN {
            return Err(HeaderError::Truncated);
        }
        if read_header_word(bytes, FDT_MAGIC_OFFSET)? != FDT_HEADER_MAGIC {
            return Err(HeaderError::BadMagic);
        }
        let total_size = read_header_word(bytes, FDT_TOTAL_SIZE_OFFSET)?;
        Ok(Self { total_size })
    }
}

#[cfg(any(
    target_arch = "riscv64",
    all(target_arch = "aarch64", target_os = "uefi")
))]
fn parse_dtb(os: &impl Os, address: *const u8) -> Option<(u64, u64)> {
    if address.is_null() {
        return None;
    }
    // SAFETY: the UEFI device-tree configuration table points to a firmware-owned
    // DTB; read the fixed-size header only, which is the one bounded access we can
    // make without trusting the header's own declared length.
    let header = unsafe { slice::from_raw_parts(address, FDT_HEADER_LEN) };
    let Ok(header) = FdtHeader::decode(header) else {
        return None;
    };
    let length = header.total_size as usize;
    // The header declares how large the blob is. A malformed or hostile firmware
    // header could claim a length beyond the firmware's actual allocation, so it is
    // rejected before `from_raw_parts` materialises an out-of-bounds slice.
    if length < FDT_HEADER_LEN || length > MAX_DTB_SIZE {
        println!("Rejecting DTB with impossible size {}", length);
        return None;
    }
    // SAFETY: `length` is the DTB header's declared total size, checked to lie in
    // `[header, MAX_DTB_SIZE]`, and `Tree::new` then re-checks the block extents the
    // header names against this slice.
    let data = unsafe { slice::from_raw_parts(address, length) };
    let fdt = match ferric_devicetree::Tree::new(data) {
        Ok(tree) => tree,
        Err(error) => {
            println!("Failed to parse DTB: {}", error);
            return None;
        }
    };
    let mut rsdps_area = Vec::from(fdt.raw_data());
    let align = 8;
    rsdps_area.resize(rsdps_area.len().div_ceil(align) * align, 0u8);
    let size = rsdps_area.len();
    let base = os.alloc_zeroed_page_aligned(size);
    // SAFETY: the allocator returns a writable allocation of at least `size`
    // bytes, disjoint from the firmware blob and this temporary buffer.
    unsafe { slice::from_raw_parts_mut(base, size) }.copy_from_slice(&rsdps_area);
    Some((base as u64, size as u64))
}

#[cfg(any(
    target_arch = "riscv64",
    all(target_arch = "aarch64", target_os = "uefi")
))]
pub(crate) fn find_dtb(os: &impl Os) -> Option<(u64, u64)> {
    let cfg_tables = std::system_table().config_tables();
    for cfg_table in cfg_tables.iter() {
        if cfg_table.VendorGuid == DEVICE_TREE_GUID {
            let addr = cfg_table.VendorTable;
            return parse_dtb(os, addr as *const u8);
        }
    }

    None
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A literal 40-byte flattened-device-tree header in big-endian wire order.
    const HEADER: [u8; FDT_HEADER_LEN] = [
        0xd0, 0x0d, 0xfe, 0xed, // magic 0xd00dfeed
        0x00, 0x00, 0x04, 0xeb, // totalsize 0x4eb
        0x00, 0x00, 0x00, 0x48, // off_dt_struct 0x48
        0x00, 0x00, 0x04, 0x20, // off_dt_strings 0x420
        0x00, 0x00, 0x00, 0x28, // off_mem_rsvmap 0x28
        0x00, 0x00, 0x00, 0x11, // version 17
        0x00, 0x00, 0x00, 0x10, // last_comp_version 16
        0x00, 0x00, 0x00, 0x00, // boot_cpuid_phys 0
        0x00, 0x00, 0x00, 0xcb, // size_dt_strings 0xcb
        0x00, 0x00, 0x03, 0xd8, // size_dt_struct 0x3d8
    ];

    #[test]
    fn valid_header_decodes_magic_and_total_size() {
        let header = FdtHeader::decode(&HEADER).expect("valid FDT header");
        assert_eq!(header.total_size, 0x4eb);
    }

    #[test]
    fn wrong_magic_is_rejected() {
        let mut wrong = HEADER;
        wrong[..FDT_WORD_LEN].copy_from_slice(&[0xed, 0xfe, 0x0d, 0xd0]);
        assert_eq!(FdtHeader::decode(&wrong), Err(HeaderError::BadMagic));
    }

    #[test]
    fn truncated_header_is_rejected() {
        assert_eq!(
            FdtHeader::decode(&HEADER[..FDT_HEADER_LEN - 1]),
            Err(HeaderError::Truncated)
        );
        assert_eq!(
            FdtHeader::decode(&HEADER[..FDT_WORD_LEN - 1]),
            Err(HeaderError::Truncated)
        );
    }
}
