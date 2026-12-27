use pci_types::capability::PciCapabilityAddress;
use pci_types::ConfigRegionAccess;
use serde::{Deserialize, Serialize};
use simple_endian::LittleEndian;

#[derive(Clone, Debug, Eq, Hash, PartialEq, Serialize, Deserialize)]
pub struct VendorSpecificCapability {
    pub data: Vec<u8>,
}

/// Encodes a configuration-space dword in its little-endian wire order.
fn le_dword_bytes(value: u32) -> [u8; 4] {
    LittleEndian::<u32>::from(value).to_bits().to_ne_bytes()
}

/// Builds a vendor-specific capability's payload from the configuration dwords it spans,
/// dropping the three-byte capability header (id, next pointer and length).
fn vendor_capability_data(dwords: &[u32]) -> Vec<u8> {
    let mut raw_data = dwords
        .iter()
        .flat_map(|&dword| le_dword_bytes(dword))
        .collect::<Vec<u8>>();
    raw_data.drain(3..).collect()
}

impl VendorSpecificCapability {
    pub unsafe fn parse(addr: PciCapabilityAddress, access: &dyn ConfigRegionAccess) -> Self {
        let dword = access.read(addr.address, addr.offset);
        let length = ((dword >> 16) & 0xFF) as u16;
        // let next = (dword >> 8) & 0xFF;
        // log::trace!(
        //     "Vendor specific offset: {:#02x} next: {next:#02x} cap len: {length:#02x}",
        //     addr.offset
        // );
        let data = if length > 0 {
            assert!(
                length > 3 && length % 4 == 0,
                "invalid range length: {}",
                length
            );
            let dwords = (addr.offset..addr.offset + length)
                .step_by(4)
                .map(|offset| access.read(addr.address, offset))
                .collect::<Vec<u32>>();
            vendor_capability_data(&dwords)
        } else {
            log::warn!("Vendor specific capability is invalid");
            Vec::new()
        };
        VendorSpecificCapability { data }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dwords_encode_in_little_endian_byte_order() {
        assert_eq!(le_dword_bytes(0x1234_5678), [0x78, 0x56, 0x34, 0x12]);
        assert_eq!(le_dword_bytes(0x0000_0008), [0x08, 0x00, 0x00, 0x00]);
    }

    #[test]
    fn vendor_payload_skips_the_three_byte_header() {
        // Wire bytes: id 0x09, next 0x00, length 0x08, then data AA BB CC DD EE.
        let dwords = [0xAA08_0009, 0xEEDD_CCBB];
        assert_eq!(
            vendor_capability_data(&dwords),
            vec![0xAA, 0xBB, 0xCC, 0xDD, 0xEE]
        );
    }
}
