//! Literal-byte fixtures that pin the MSI message payload's little-endian wire layout.

use ferric_iommu::abi::MsiMessage;

#[test]
fn msi_message_has_literal_little_endian_bytes() {
    let message = MsiMessage {
        address: 0x0102_0304_0506_0708,
        data: 0x1122_3344,
    };
    // The 64-bit address then the 32-bit data, little-endian, packed into 12 bytes.
    let fixture: [u8; MsiMessage::BYTES] = [
        0x08, 0x07, 0x06, 0x05, 0x04, 0x03, 0x02, 0x01, 0x44, 0x33, 0x22, 0x11,
    ];
    assert_eq!(fixture.len(), 12);
    assert_eq!(message.to_bytes(), fixture);
    assert_eq!(MsiMessage::from_bytes(&fixture), Some(message));

    // The remappable-format MSI example from the scheme ABI.
    let example = MsiMessage {
        address: 0xfee0_0074,
        data: 0x1234_5678,
    };
    let fixture = [
        0x74, 0x00, 0xe0, 0xfe, 0x00, 0x00, 0x00, 0x00, 0x78, 0x56, 0x34, 0x12,
    ];
    assert_eq!(example.to_bytes(), fixture);
    assert_eq!(MsiMessage::from_bytes(&fixture), Some(example));

    // Payloads of any length other than exactly 12 bytes are rejected.
    assert_eq!(MsiMessage::from_bytes(&fixture[..11]), None);
    assert_eq!(MsiMessage::from_bytes(&[0; 13]), None);
    assert_eq!(MsiMessage::from_bytes(&[]), None);
}
