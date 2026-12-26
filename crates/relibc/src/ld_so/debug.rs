//! Debugger link map exported through `_r_debug`.
//!
//! Each loaded object is described by a `LinkMap` node. Registration returns a
//! [`LinkMapHandle`] that unlinks and frees the entry when dropped, announcing
//! an `RtDelete`/`RtConsistent` rendezvous around a committed unload so a
//! debugger never keeps a stale entry for an unmapped object. The rendezvous
//! holds the loader lock so it cannot interleave with a load's `RtAdd`
//! transaction. Failed-load cleanup happens inside that enclosing `RtAdd`
//! transaction and only unlinks.

use crate::{c_str::CString, platform::types::c_char};
use alloc::boxed::Box;
use core::ptr;

use super::linker::with_loader_lock;

#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RTLDState {
    /// Mapping change is complete.
    RtConsistent,
    /// Beginning to add a new object.
    RtAdd,
    /// Beginning to remove an object mapping.
    RtDelete,
}

/// Data structure for sharing debugging information from the
/// run-time dynamic linker for loaded ELF shared objects.
#[repr(C)]
pub struct RTLDDebug {
    /// Version number for this protocol.
    r_version: i32,
    /// Head of the chain of loaded objects.
    r_map: *mut LinkMap,
    //struct link_map *r_map;
    /// This is the address of a function internal to the run-time linker,
    /// that will always be called when the linker begins to map in a
    /// library or unmap it, and again when the mapping change is complete.
    /// The debugger can set a breakpoint at this address if it wants to
    /// notice shared object mapping changes.
    pub r_brk: extern "C" fn(),

    /// This state value describes the mapping change taking place when
    /// the `r_brk' address is called.
    pub state: RTLDState,

    ///  Base address the linker is loaded at.
    pub r_ldbase: usize,
}

impl RTLDDebug {
    const NEW: Self = RTLDDebug {
        r_version: 1,
        r_map: ptr::null_mut::<LinkMap>(),
        r_brk: _dl_debug_state,
        state: RTLDState::RtConsistent,
        r_ldbase: 0,
    };

    /// Appends an object to the link map and returns a handle that removes the
    /// entry when dropped.
    #[must_use = "the entry is removed when the returned handle is dropped"]
    pub fn insert(&mut self, l_addr: usize, name: &str, l_ld: usize) -> LinkMapHandle {
        if self.r_map.is_null() {
            self.r_map = LinkMap::new_with_args(l_addr, name, l_ld);
        } else {
            unsafe { (*self.r_map).add_object(l_addr, name, l_ld) };
        }
        LinkMapHandle { l_addr }
    }

    /// Inserts an object at the head of the link map and returns a handle that
    /// removes the entry when dropped.
    #[must_use = "the entry is removed when the returned handle is dropped"]
    pub fn insert_first(&mut self, l_addr: usize, name: &str, l_ld: usize) -> LinkMapHandle {
        if self.r_map.is_null() {
            self.r_map = LinkMap::new_with_args(l_addr, name, l_ld);
        } else {
            let tmp = self.r_map;
            self.r_map = LinkMap::new_with_args(l_addr, name, l_ld);
            unsafe { (*self.r_map).link(&mut *tmp) };
        }
        LinkMapHandle { l_addr }
    }

    /// Removes the first link-map entry whose load address is `l_addr`.
    ///
    /// Returns `true` if an entry was removed.
    pub fn remove(&mut self, l_addr: usize) -> bool {
        let mut prev = ptr::null_mut::<LinkMap>();
        let mut node = self.r_map;
        while !node.is_null() {
            // SAFETY: `node` is a live node owned by this link map.
            let next = unsafe { (*node).l_next };
            let node_addr = unsafe { (*node).l_addr };
            if node_addr == l_addr {
                if prev.is_null() {
                    self.r_map = next;
                } else {
                    // SAFETY: `prev` is the live predecessor of `node`.
                    unsafe { (*prev).l_next = next };
                }
                if !next.is_null() {
                    // SAFETY: `next` is the live successor of `node`.
                    unsafe { (*next).l_prev = prev };
                }
                // SAFETY: `node` was allocated with `Box::into_raw` in
                // `LinkMap::new` and is unlinked above; its `Drop` frees
                // `l_name` too.
                unsafe { drop(Box::from_raw(node)) };
                return true;
            }
            prev = node;
            node = next;
        }
        false
    }

    /// Returns `true` when the link map has no entries.
    pub fn is_empty(&self) -> bool {
        self.r_map.is_null()
    }
}

/// Registration of an object in [`_r_debug`]'s link map.
///
/// Dropping the handle removes the entry and, unless a load's `RtAdd`
/// transaction is in progress, announces `RtDelete` and `RtConsistent` through
/// the debugger hook. Keep it alive for as long as the object's mapping is
/// valid so a debugger never sees a stale `LinkMap`.
pub struct LinkMapHandle {
    l_addr: usize,
}

impl Drop for LinkMapHandle {
    fn drop(&mut self) {
        // Failed-load cleanup removes partially built entries while the
        // enclosing `DebugStateGuard` owns the `RtAdd` transaction; another
        // thread's load can also hold that state. Keep the transaction and
        // leave the final `RtConsistent` notification to the guard.
        {
            let mut debug = _r_debug.lock();
            if matches!(debug.state, RTLDState::RtAdd) {
                let removed = debug.remove(self.l_addr);
                debug_assert!(removed, "link-map entry was already removed");
                return;
            }
        }

        // Hold the loader lock across both notifications so a load, which owns
        // the same lock from `DebugStateGuard::new` until its final
        // `RtConsistent`, cannot interleave its `RtAdd` transaction between
        // them. Without a loader lock (early startup, or isolated host tests)
        // the state checks still leave an active `RtAdd` transaction to its
        // guard instead of reporting `RtConsistent` over it.
        with_loader_lock(|| {
            {
                let mut debug = _r_debug.lock();
                if matches!(debug.state, RTLDState::RtAdd) {
                    let removed = debug.remove(self.l_addr);
                    debug_assert!(removed, "link-map entry was already removed");
                    return;
                }
                debug.state = RTLDState::RtDelete;
            }
            notify_debugger();

            let mut debug = _r_debug.lock();
            let removed = debug.remove(self.l_addr);
            debug_assert!(removed, "link-map entry was already removed");
            if matches!(debug.state, RTLDState::RtAdd) {
                return;
            }
            debug.state = RTLDState::RtConsistent;
            drop(debug);
            notify_debugger();
        });
    }
}

/// Invokes the debugger rendezvous hook stored in [`_r_debug`] without holding
/// the debug-map lock, so the hook can inspect `_r_debug`.
///
/// `r_brk` points at [`_dl_debug_state`] in normal operation; host tests replace
/// it to observe the state transitions.
pub(super) fn notify_debugger() {
    let hook = _r_debug.lock().r_brk;
    hook();
}

/// SAFETY: safe as long as caller wraps the instance in a mutex,
/// or similar structure that guarantees exclusive mutable access.
/// Separate instances must not contain pointers to the same LinkMap instance.
unsafe impl Send for RTLDDebug {}
/// SAFETY: safe as long as caller wraps the instance in a mutex,
/// or similar structure that guarantees exclusive mutable access.
/// Separate instances must not contain pointers to the same LinkMap instance.
unsafe impl Sync for RTLDDebug {}

#[repr(C)]
struct LinkMap {
    /* These members are part of the protocol with the debugger.
    This is the same format used in SVR4.  */
    /// Difference between the address in the ELF
    /// file and the addresses in memory.
    l_addr: usize,
    /// Absolute file name object was found in.
    l_name: *const c_char,
    /// Dynamic section of the shared object.
    l_ld: usize,
    l_next: *mut LinkMap,
    l_prev: *mut LinkMap,
}

impl Drop for LinkMap {
    fn drop(&mut self) {
        if !self.l_name.is_null() {
            // SAFETY: `new_with_args` stores a pointer from `CString::into_raw`,
            // and this node owns it until it is dropped.
            unsafe { drop(CString::from_raw(self.l_name.cast_mut())) };
        }
    }
}

impl LinkMap {
    fn new() -> *mut Self {
        let map = Box::new(LinkMap {
            l_addr: 0,
            l_name: ptr::null(),
            l_ld: 0,
            l_next: ptr::null_mut(),
            l_prev: ptr::null_mut(),
        });
        Box::into_raw(map)
    }
    fn link(&mut self, map: &mut LinkMap) {
        map.l_prev = ptr::from_mut::<LinkMap>(self);
        self.l_next = ptr::from_mut::<LinkMap>(map);
    }
    fn new_with_args(l_addr: usize, name: &str, l_ld: usize) -> *mut Self {
        let map = LinkMap::new();
        unsafe {
            (*map).l_addr = l_addr;
            (*map).l_ld = l_ld;
            let c_name = CString::new(name).unwrap();
            (*map).l_name = c_name.into_raw().cast_const();
        }
        map
    }

    fn add_object(&mut self, l_addr: usize, name: &str, l_ld: usize) {
        let node = LinkMap::new_with_args(l_addr, name, l_ld);
        let mut last = self;
        while !last.l_next.is_null() {
            last = unsafe { last.l_next.as_mut() }.unwrap();
        }
        unsafe {
            (*node).l_prev = last;
            last.l_next = node;
        }
    }
}

/*
 * Gdb may be looking for this fuction with that exact name and set
 * break point there
 */
#[linkage = "weak"]
#[unsafe(no_mangle)]
pub extern "C" fn _dl_debug_state() {}

#[unsafe(no_mangle)]
pub static _r_debug: spin::Mutex<RTLDDebug> = spin::Mutex::new(RTLDDebug::NEW);
