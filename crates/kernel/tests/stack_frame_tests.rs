//! The panic stack walk labels a saved user frame pointer as a user frame, not a guard page.

use crate::stack_frame::{FrameClass, classify_frame};

const USER_END: usize = 0x0000_8000_0000_0000;

#[test]
fn user_frame_pointer_is_not_a_guard_page() {
    let fp = 0x0000_7fff_ffff_e760;
    let pc = 0x0000_0000_0027_de54;
    assert_eq!(
        classify_frame(fp, pc, USER_END, |_| false),
        FrameClass::UserFrame
    );
}

#[test]
fn user_return_address_is_a_user_frame() {
    let fp = 0xffff_8000_45bb_fd30;
    let pc = 0x0000_0000_f200_0001;
    assert_eq!(
        classify_frame(fp, pc, USER_END, |_| true),
        FrameClass::UserFrame
    );
}

#[test]
fn unmapped_kernel_frame_is_a_guard_page() {
    let fp = 0xffff_8000_0000_1000;
    let pc = 0xffff_8000_0000_1010;
    let mapped = |addr| addr != fp;
    assert_eq!(
        classify_frame(fp, pc, USER_END, mapped),
        FrameClass::GuardPage
    );
}

#[test]
fn unaligned_kernel_frame_is_a_guard_page() {
    let fp = 0xffff_8000_0000_1001;
    let pc = 0xffff_8000_0000_1010;
    assert_eq!(
        classify_frame(fp, pc, USER_END, |_| true),
        FrameClass::GuardPage
    );
}

#[test]
fn mapped_aligned_kernel_frame_is_kernel() {
    let fp = 0xffff_8000_0000_1000;
    let pc = 0xffff_8000_0000_1010;
    assert_eq!(
        classify_frame(fp, pc, USER_END, |_| true),
        FrameClass::Kernel
    );
}
