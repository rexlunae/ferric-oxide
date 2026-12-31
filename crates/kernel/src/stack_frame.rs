//! Classification of a frame in the kernel's panic stack walk.
//!
//! The panic walker follows frame pointers through the kernel stack. A frame pointer
//! below `USER_END_OFFSET` is the user context saved by an exception entry, not a
//! guard page: the walker labels it as a user frame and stops instead of reporting
//! a stack overflow. Frames in the kernel half still need aligned, mapped pointers.
//!
//! The module depends only on `core` so `crates/kernel/tests` checks it on the host.

/// How a candidate frame from the kernel stack walk is classified.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FrameClass {
    /// The frame pointer or return address is in the user half of the address space.
    UserFrame,
    /// The frame is in the kernel half but is unaligned or not mapped.
    GuardPage,
    /// The frame is aligned, mapped and in the kernel half.
    Kernel,
}

/// Classifies the frame with frame pointer `fp` and return address `pc` for a kernel stack
/// walk. `user_end` is the first address above user space; `mapped` reports whether a
/// kernel-half address is translated by the current page tables.
pub(crate) fn classify_frame(
    fp: usize,
    pc: usize,
    user_end: usize,
    mapped: impl Fn(usize) -> bool,
) -> FrameClass {
    if fp < user_end || pc < user_end {
        return FrameClass::UserFrame;
    }
    if !fp.is_multiple_of(size_of::<usize>()) || !pc.is_multiple_of(size_of::<usize>()) {
        return FrameClass::GuardPage;
    }
    if !mapped(fp) || !mapped(pc) {
        return FrameClass::GuardPage;
    }
    FrameClass::Kernel
}
