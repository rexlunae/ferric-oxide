//! Literal-byte fixtures that pin the payload records' little-endian wire layouts.

use ferric_regbuf::abi::{Access, BytesError, GrantId, GrantInfo, GrantSpec, Usage};

#[test]
fn grant_info_has_literal_little_endian_bytes() {
    let info = GrantInfo {
        id: GrantId::new(0x0102_0304_0506_0708),
        spec: GrantSpec::new(
            Access::ReadWrite,
            0x1122_3344_5566_7788,
            0x0102_0304_0506_0708,
        )
        .expect("valid range"),
        revoked: true,
    };
    // Five little-endian u64 words: ID, access (3 = rw), offset, length, revoked (1).
    let fixture: [u8; GrantInfo::BYTES] = [
        0x08, 0x07, 0x06, 0x05, 0x04, 0x03, 0x02, 0x01, 0x03, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x88, 0x77, 0x66, 0x55, 0x44, 0x33, 0x22, 0x11, 0x08, 0x07, 0x06, 0x05, 0x04, 0x03,
        0x02, 0x01, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    ];
    assert_eq!(fixture.len(), 40);
    assert_eq!(info.to_bytes(), fixture);
    assert_eq!(GrantInfo::from_bytes(&fixture), Ok(info));

    // A read-only, live grant has access 1 and revoked 0.
    let read = GrantInfo {
        id: GrantId::new(1),
        spec: GrantSpec::new(Access::Read, 0x1000, 0x2000).expect("valid range"),
        revoked: false,
    };
    let fixture = [
        0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x10, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x20, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    ];
    assert_eq!(read.to_bytes(), fixture);
    assert_eq!(GrantInfo::from_bytes(&fixture), Ok(read));

    // Invalid field values are still rejected from literal bytes.
    let mut bad = fixture;
    bad[8] = 2;
    assert_eq!(GrantInfo::from_bytes(&bad), Err(BytesError::Value));
    let mut bad = fixture;
    bad[32] = 2;
    assert_eq!(GrantInfo::from_bytes(&bad), Err(BytesError::Value));
    assert_eq!(
        GrantInfo::from_bytes(&fixture[..39]),
        Err(BytesError::Length)
    );
    assert_eq!(GrantInfo::from_bytes(&[0; 41]), Err(BytesError::Length));
}

#[test]
fn usage_has_literal_little_endian_bytes() {
    let usage = Usage {
        pinned: 0x0102_0304_0506_0708,
        limit: Some(0x1122_3344_5566_7788),
        total: 0x0102_0304_0506_0708,
        total_limit: 0x1122_3344_5566_7788,
    };
    // Four little-endian u64 words: pinned, limit, total, total limit.
    let fixture = [
        0x08, 0x07, 0x06, 0x05, 0x04, 0x03, 0x02, 0x01, 0x88, 0x77, 0x66, 0x55, 0x44, 0x33, 0x22,
        0x11, 0x08, 0x07, 0x06, 0x05, 0x04, 0x03, 0x02, 0x01, 0x88, 0x77, 0x66, 0x55, 0x44, 0x33,
        0x22, 0x11,
    ];
    assert_eq!(fixture.len(), Usage::BYTES);
    assert_eq!(usage.to_bytes(), fixture);
    assert_eq!(Usage::from_bytes(&fixture), Ok(usage));

    // No limit is the u64::MAX sentinel word.
    let unlimited = Usage {
        pinned: 1,
        limit: None,
        total: 2,
        total_limit: u64::MAX,
    };
    let fixture = [
        0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff,
        0xff, 0x02, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff,
        0xff, 0xff,
    ];
    assert_eq!(unlimited.to_bytes(), fixture);
    assert_eq!(Usage::from_bytes(&fixture), Ok(unlimited));
    assert_eq!(Usage::from_bytes(&fixture[..31]), Err(BytesError::Length));
    assert_eq!(Usage::from_bytes(&[0; 33]), Err(BytesError::Length));
}
