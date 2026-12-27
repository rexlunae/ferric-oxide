//! Literal-byte fixtures pinning the little-endian VMCB layout.

use ferric_svm::vmcb::{self, Segment, SegmentRegister, Vmcb};

#[test]
fn fields_have_literal_little_endian_bytes() {
    let mut vmcb = Vmcb::new();
    vmcb.write(vmcb::TSC_OFFSET, 0x0102_0304_0506_0708)
        .expect("fits");
    vmcb.write(vmcb::ASID, 0x1122_3344).expect("fits");
    vmcb.write(vmcb::PAUSE_FILTER_THRESHOLD, 0x1234)
        .expect("fits");
    vmcb.write(vmcb::TLB_CONTROL, 7).expect("fits");
    let bytes = vmcb.as_bytes();
    assert_eq!(
        &bytes[0x050..0x058],
        &[0x08, 0x07, 0x06, 0x05, 0x04, 0x03, 0x02, 0x01]
    );
    assert_eq!(&bytes[0x058..0x05c], &[0x44, 0x33, 0x22, 0x11]);
    assert_eq!(&bytes[0x03c..0x03e], &[0x34, 0x12]);
    assert_eq!(bytes[0x05c], 7);

    let read = Vmcb::from_bytes(*bytes);
    assert_eq!(read.read(vmcb::TSC_OFFSET), 0x0102_0304_0506_0708);
    assert_eq!(read.read(vmcb::ASID), 0x1122_3344);
    assert_eq!(read.read(vmcb::PAUSE_FILTER_THRESHOLD), 0x1234);
    assert_eq!(read.read(vmcb::TLB_CONTROL), 7);

    // A literal on-wire dword and qword decode to their little-endian values.
    let mut raw = [0u8; vmcb::BYTES];
    raw[0x040..0x048].copy_from_slice(&[0xef, 0xcd, 0xab, 0x89, 0x67, 0x45, 0x23, 0x01]);
    raw[0x058..0x05c].copy_from_slice(&[0x44, 0x33, 0x22, 0x11]);
    let fixture = Vmcb::from_bytes(raw);
    assert_eq!(fixture.read(vmcb::IOPM_BASE), 0x0123_4567_89ab_cdef);
    assert_eq!(fixture.read(vmcb::ASID), 0x1122_3344);
}

#[test]
fn segments_have_literal_little_endian_bytes() {
    let mut vmcb = Vmcb::new();
    let code = Segment {
        selector: 0x1234,
        attributes: 0xabcd,
        limit: 0x1122_3344,
        base: 0x0102_0304_0506_0708,
    };
    vmcb.set_segment(SegmentRegister::Cs, code);
    let at = 0x410usize;
    let fixture = [
        0x34, 0x12, // selector
        0xcd, 0xab, // attributes
        0x44, 0x33, 0x22, 0x11, // limit
        0x08, 0x07, 0x06, 0x05, 0x04, 0x03, 0x02, 0x01, // base
    ];
    assert_eq!(&vmcb.as_bytes()[at..at + fixture.len()], &fixture);

    // Nothing outside the segment record changes.
    let mut raw = [0u8; vmcb::BYTES];
    raw[at..at + fixture.len()].copy_from_slice(&fixture);
    assert_eq!(vmcb.as_bytes(), &raw);
    assert_eq!(Vmcb::from_bytes(raw).segment(SegmentRegister::Cs), code);
}

#[test]
fn clean_bits_have_literal_little_endian_bytes() {
    let mut vmcb = Vmcb::new();
    vmcb.mark_all_clean();
    assert_eq!(&vmcb.as_bytes()[0xc0..0xc4], &[0xff, 0x0f, 0x00, 0x00]);
    assert_eq!(vmcb.clean_bits(), 0x0fff);

    // CR3 uses clean bit 5.
    vmcb.write(vmcb::CR3, 0x0010_0000).expect("fits");
    assert_eq!(&vmcb.as_bytes()[0x550..0x558], &[0, 0, 0x10, 0, 0, 0, 0, 0]);
    assert_eq!(&vmcb.as_bytes()[0xc0..0xc4], &[0xdf, 0x0f, 0x00, 0x00]);
    assert_eq!(vmcb.clean_bits(), 0x0fdf);

    vmcb.mark_all_dirty();
    assert_eq!(&vmcb.as_bytes()[0xc0..0xc4], &[0x00, 0x00, 0x00, 0x00]);
    assert_eq!(vmcb.clean_bits(), 0);

    let mut raw = [0u8; vmcb::BYTES];
    raw[0xc0..0xc4].copy_from_slice(&[0xfd, 0x0e, 0x00, 0x00]);
    assert_eq!(Vmcb::from_bytes(raw).clean_bits(), 0x0efd);
}
