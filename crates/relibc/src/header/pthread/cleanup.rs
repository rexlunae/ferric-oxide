//! Thread cancellation cleanup stack (`pthread_cleanup_push` / `pthread_cleanup_pop`).

use core::cell::Cell;

use crate::platform::types::{c_int, c_void};

/// Node stored on a thread's stack by `pthread_cleanup_push` (and internal
/// loader/iteration guards) to register a thread-exit cleanup routine.
#[repr(C)]
pub(crate) struct CleanupLinkedListEntry {
    routine: extern "C" fn(*mut c_void),
    arg: *mut c_void,
    prev: *const c_void,
}

impl CleanupLinkedListEntry {
    pub(crate) const fn new(routine: extern "C" fn(*mut c_void), arg: *mut c_void) -> Self {
        Self {
            routine,
            arg,
            prev: core::ptr::null(),
        }
    }
}

#[thread_local]
pub(crate) static CLEANUP_LL_HEAD: Cell<*const CleanupLinkedListEntry> =
    Cell::new(core::ptr::null());

// TODO: unwind? setjmp/longjmp?

/// Pushes a stack-allocated cleanup entry onto the calling thread's cleanup
/// handler stack.
///
/// # Safety
///
/// `new_entry` must point to a valid, initialized `CleanupLinkedListEntry` that
/// remains alive on the calling thread's stack until popped by
/// [`__relibc_internal_pthread_cleanup_pop`] or thread exit.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn __relibc_internal_pthread_cleanup_push(new_entry: *mut c_void) {
    let new_entry = unsafe { &mut *new_entry.cast::<CleanupLinkedListEntry>() };

    new_entry.prev = CLEANUP_LL_HEAD.get().cast();
    CLEANUP_LL_HEAD.set(new_entry);
}

/// Pops the top cleanup entry from the calling thread's cleanup handler stack,
/// executing its routine when `execute` is non-zero.
///
/// # Safety
///
/// The calling thread's cleanup stack must be non-empty, with a live entry at
/// its head pushed by [`__relibc_internal_pthread_cleanup_push`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn __relibc_internal_pthread_cleanup_pop(execute: c_int) {
    let prev_head = unsafe { CLEANUP_LL_HEAD.get().read() };
    CLEANUP_LL_HEAD.set(prev_head.prev.cast());

    if execute != 0 {
        (prev_head.routine)(prev_head.arg);
    }
}

/// Pops and executes every registered cleanup handler on the calling thread in
/// LIFO order.
///
/// Each entry is unlinked from [`CLEANUP_LL_HEAD`] before its routine runs, so
/// a routine that calls `pthread_exit` (or a deferred finalizer that later
/// re-enters thread exit) never re-executes an already-popped handler.
pub(crate) unsafe fn run_cleanup_handlers() {
    loop {
        let ptr = CLEANUP_LL_HEAD.get();
        if ptr.is_null() {
            break;
        }
        // SAFETY: pushed entries live on the exiting thread's stack until
        // popped here or by `__relibc_internal_pthread_cleanup_pop`.
        let entry = unsafe { ptr.read() };
        CLEANUP_LL_HEAD.set(entry.prev.cast());

        (entry.routine)(entry.arg);
    }
}
