//! Literal-byte fixtures that pin the image record's little-endian wire layout.

use ferric_procinfo::{ImageRecord, MAX_IMAGE_RECORD, RecordError};

#[test]
fn image_record_has_literal_little_endian_bytes() {
    let record = ImageRecord {
        base: 0x7f12_3000,
        path: "/usr/lib/libc.so",
    };
    let fixture = [
        0x00, 0x30, 0x12, 0x7f, 0x00, 0x00, 0x00, 0x00, // base, little-endian
        b'/', b'u', b's', b'r', b'/', b'l', b'i', b'b', b'/', b'l', b'i', b'b', b'c', b'.', b's',
        b'o',
    ];
    let mut buf = [0; MAX_IMAGE_RECORD];
    let len = record.encode(&mut buf).expect("fits");
    assert_eq!(fixture.len(), 8 + record.path.len());
    assert_eq!(&buf[..len], fixture);
    assert_eq!(ImageRecord::decode(&fixture), Ok(record));

    // The higher bytes of the little-endian u64 are exercised too.
    let high = ImageRecord {
        base: 0x0102_0304_0506_0708,
        path: "/bin/init",
    };
    let fixture = [
        0x08, 0x07, 0x06, 0x05, 0x04, 0x03, 0x02, 0x01, // base, little-endian
        b'/', b'b', b'i', b'n', b'/', b'i', b'n', b'i', b't',
    ];
    let mut buf = [0; MAX_IMAGE_RECORD];
    let len = high.encode(&mut buf).expect("fits");
    assert_eq!(&buf[..len], fixture);
    assert_eq!(ImageRecord::decode(&fixture), Ok(high));

    // A truncated bias or a missing or non-UTF-8 path is still rejected.
    assert_eq!(ImageRecord::decode(&[1, 2, 3]), Err(RecordError::Short));
    assert_eq!(ImageRecord::decode(&[0; 8]), Err(RecordError::Path));
    assert_eq!(
        ImageRecord::decode(&[0, 0, 0, 0, 0, 0, 0, 0, 0xff]),
        Err(RecordError::Path)
    );
}
