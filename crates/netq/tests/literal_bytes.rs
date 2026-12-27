//! Literal-byte fixtures that pin the ring entries' little-endian wire layout.

use ferric_netq::desc::{
    DescError, FRAME_ENTRY_BYTES, PACKET_ENTRY_BYTES, Packet, decode_frame, encode_frame,
};
use ferric_netq::umem::{FrameError, FrameSize, MAX_FRAMES, Umem};

fn umem() -> Umem {
    Umem::new(16 * 2048, FrameSize::Bytes2048).expect("a valid UMEM")
}

#[test]
fn frame_entry_has_literal_little_endian_bytes() {
    let umem = umem();
    // Frame 5 starts at 5 * 2048 = 10240 = 0x2800.
    let frame = umem.frame(5).expect("frame 5");
    let fixture = [0x00, 0x28, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00];
    assert_eq!(fixture.len(), FRAME_ENTRY_BYTES);
    assert_eq!(encode_frame(frame), fixture);
    assert_eq!(decode_frame(fixture, &umem), Ok(frame));

    // A larger UMEM exercises the higher bytes of the little-endian u64 offset.
    let large = Umem::new(MAX_FRAMES * 4096, FrameSize::Bytes4096).expect("the frame limit");
    let frame = large.frame(0x0001_0203).expect("frame 66051");
    let fixture = [0x00, 0x30, 0x20, 0x10, 0x00, 0x00, 0x00, 0x00];
    assert_eq!(encode_frame(frame), fixture);
    assert_eq!(decode_frame(fixture, &large), Ok(frame));

    // Decoding still rejects misaligned and past-end offsets from literal bytes.
    assert_eq!(
        decode_frame([100, 0, 0, 0, 0, 0, 0, 0], &umem),
        Err(FrameError::Unaligned { offset: 100 })
    );
    let past = 16 * 2048;
    let fixture = [0x00, 0x80, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00];
    assert_eq!(
        decode_frame(fixture, &umem),
        Err(FrameError::OutOfRange { offset: past })
    );
}

#[test]
fn packet_descriptor_has_literal_little_endian_bytes() {
    let umem = umem();

    // Frame 0, a full frame of 2048 bytes (0x0800), flags 0.
    let first = Packet::new(&umem, umem.frame(0).expect("frame 0"), 2048).expect("a full frame");
    let fixture = [
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x08, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00,
    ];
    assert_eq!(fixture.len(), PACKET_ENTRY_BYTES);
    assert_eq!(first.to_bytes(), fixture);
    assert_eq!(Packet::from_bytes(fixture, &umem), Ok(first));

    // Frame 5 at 0x2800, length 1500 (0x05dc), flags 0.
    let frame = umem.frame(5).expect("frame 5");
    let packet = Packet::new(&umem, frame, 1500).expect("fits the frame");
    let fixture = [
        0x00, 0x28, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xdc, 0x05, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00,
    ];
    assert_eq!(packet.to_bytes(), fixture);
    assert_eq!(Packet::from_bytes(fixture, &umem), Ok(packet));

    // A literal descriptor with a reserved flag set is refused.
    let flagged = [
        0x00, 0x28, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xdc, 0x05, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x80,
    ];
    assert_eq!(
        Packet::from_bytes(flagged, &umem),
        Err(DescError::Flags { flags: 0x8000_0000 })
    );
}
