//! Literal-byte fixtures pinning the little-endian wire encodings of the trace records.

use ferric_trace::abi::{UserRecord, UserRecordError};
use ferric_trace::kernel;

#[test]
fn user_record_has_literal_little_endian_bytes() {
    // SCHED_PROC_EXIT is event id 24 (0x18) and takes three arguments.
    let record = UserRecord::new(
        &kernel::SCHED_PROC_EXIT,
        &[42, 0x1122_3344_5566_7788, 0x0102_0304_0506_0708],
    )
    .expect("the event's arguments");
    let fixture = [
        0x18, 0x00, 0x03, 0x00, 0x00, 0x00, 0x00, 0x00, // header: id 24, 3 arguments
        0x2a, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // 42
        0x88, 0x77, 0x66, 0x55, 0x44, 0x33, 0x22, 0x11, // 0x1122_3344_5566_7788
        0x08, 0x07, 0x06, 0x05, 0x04, 0x03, 0x02, 0x01, // 0x0102_0304_0506_0708
    ];
    let mut buf = [0u8; UserRecord::MAX_BYTES];
    let len = record.encode(&mut buf);
    assert_eq!(len, fixture.len());
    assert_eq!(&buf[..len], &fixture);
    assert_eq!(UserRecord::decode(&fixture), Ok(record));
}

#[test]
fn user_record_decode_rejects_reserved_header_bytes() {
    let fixture = [
        0x18, 0x00, 0x01, 0x01, 0x00, 0x00, 0x00, 0x00, // reserved byte set
        0x2a, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // 42
    ];
    assert_eq!(UserRecord::decode(&fixture), Err(UserRecordError::Reserved));
}
