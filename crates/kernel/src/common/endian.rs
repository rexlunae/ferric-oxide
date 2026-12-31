//! Conversions for individual multi-byte words that are not part of an `Endianize` record.
//!
//! Device-tree cells and scheme words have a fixed wire byte order. `from_ne_bytes` only loads
//! already-read bytes into the wrapper's storage; `simple_endian` decides their byte order, so
//! each conversion is independent of the host's endianness. Literal-byte fixture tests pin the
//! exact byte sequence of every helper.

use simple_endian::LittleEndian;

/// Decodes a big-endian `u32` from exactly four wire bytes.
#[cfg(any(target_arch = "aarch64", target_arch = "riscv64", test))]
#[inline]
pub(crate) fn read_be_u32(bytes: [u8; 4]) -> u32 {
    use simple_endian::BigEndian;

    BigEndian::<u32>::from_bits(u32::from_ne_bytes(bytes)).to_native()
}

/// Decodes a big-endian `u64` from exactly eight wire bytes.
#[cfg(any(target_arch = "aarch64", test))]
#[inline]
pub(crate) fn read_be_u64(bytes: [u8; 8]) -> u64 {
    use simple_endian::BigEndian;

    BigEndian::<u64>::from_bits(u64::from_ne_bytes(bytes)).to_native()
}

/// Decodes a little-endian `u16` from exactly two wire bytes.
#[cfg(any(target_arch = "aarch64", test))]
#[inline]
pub(crate) fn read_le_u16(bytes: [u8; 2]) -> u16 {
    LittleEndian::<u16>::from_bits(u16::from_ne_bytes(bytes)).to_native()
}

/// Decodes a little-endian `u64` from exactly eight wire bytes.
#[inline]
pub(crate) fn read_le_u64(bytes: [u8; 8]) -> u64 {
    LittleEndian::<u64>::from_bits(u64::from_ne_bytes(bytes)).to_native()
}

/// Encodes a `u64` as eight little-endian wire bytes.
#[inline]
pub(crate) fn write_le_u64(value: u64) -> [u8; 8] {
    LittleEndian::<u64>::from(value).to_bits().to_ne_bytes()
}

/// Encodes a `u32` as four little-endian wire bytes.
#[cfg(any(target_arch = "x86", target_arch = "x86_64", test))]
#[inline]
pub(crate) fn write_le_u32(value: u32) -> [u8; 4] {
    LittleEndian::<u32>::from(value).to_bits().to_ne_bytes()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn big_endian_words_decode_literal_device_tree_cells() {
        // Device-tree properties store cells most significant byte first.
        assert_eq!(read_be_u32([0x12, 0x34, 0x56, 0x78]), 0x1234_5678);
        assert_eq!(read_be_u32([0x00, 0x00, 0x00, 0x03]), 3);
        assert_eq!(
            read_be_u64([0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08]),
            0x0102_0304_0506_0708
        );
        assert_eq!(
            read_be_u64([0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x02]),
            0x0000_0001_0000_0002
        );
    }

    #[test]
    fn little_endian_u16_words_decode_literal_acpi_fadt_bytes() {
        // The ACPI FADT ARM boot architecture flags are a little-endian u16.
        assert_eq!(read_le_u16([0x34, 0x12]), 0x1234);
        assert_eq!(read_le_u16([0x01, 0x00]), 1);
        assert_eq!(read_le_u16([0x00, 0x00]), 0);
        assert_eq!(read_le_u16([0xff, 0xff]), 0xffff);
    }

    #[test]
    fn little_endian_u64_words_decode_and_encode_literal_bytes() {
        let fixture = [0x78, 0x56, 0x34, 0x12, 0x00, 0x00, 0x00, 0x00];
        assert_eq!(read_le_u64(fixture), 0x0000_0000_1234_5678);
        assert_eq!(write_le_u64(0x0000_0000_1234_5678), fixture);
        assert_eq!(
            write_le_u64(0x0102_0304_0506_0708),
            [0x08, 0x07, 0x06, 0x05, 0x04, 0x03, 0x02, 0x01]
        );
        assert_eq!(
            read_le_u64([0x08, 0x07, 0x06, 0x05, 0x04, 0x03, 0x02, 0x01]),
            0x0102_0304_0506_0708
        );
        assert_eq!(write_le_u64(0), [0; 8]);
    }

    #[test]
    fn little_endian_u32_words_encode_literal_cpuid_vendor_bytes() {
        // CPUID leaf 0x4000_0000 returns "KVMK", "VMKV", "M\0\0\0" in EBX, ECX and EDX.
        assert_eq!(write_le_u32(0x4b4d_564b), *b"KVMK");
        assert_eq!(write_le_u32(0x564b_4d56), *b"VMKV");
        assert_eq!(write_le_u32(0x0000_004d), *b"M\0\0\0");
        assert_eq!(write_le_u32(0x7856_3412), [0x12, 0x34, 0x56, 0x78]);
    }
}
