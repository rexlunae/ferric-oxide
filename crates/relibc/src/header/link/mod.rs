//! `link.h` implementation (`dl_iterate_phdr`).
//!
//! See <https://www.man7.org/linux/man-pages/man3/dl_iterate_phdr.3.html>.

use alloc::{sync::Arc, vec::Vec};
use core::ptr;
use object::{NativeEndian, elf::PT_PHDR, read::elf::ProgramHeader as _};

use crate::{
    header::{
        elf::{AT_PHDR, AT_PHENT, AT_PHNUM},
        pthread::{
            __relibc_internal_pthread_cleanup_pop, __relibc_internal_pthread_cleanup_push,
            CleanupLinkedListEntry,
        },
        sys_auxv::getauxval,
    },
    ld_so::{
        dso::{DSO, ProgramHeader},
        linker::{Linker, complete_unload_batch},
        tcb::Tcb,
    },
    platform::types::{c_char, c_int, c_void, size_t},
    sync::Mutex,
};

/// Program header information passed to the `dl_iterate_phdr(3)` callback.
#[repr(C)]
#[allow(non_camel_case_types)]
pub struct dl_phdr_info {
    /// Base address (load bias) of the shared object.
    pub dlpi_addr: usize,
    /// NUL-terminated name of the shared object (empty string for main program).
    pub dlpi_name: *const c_char,
    /// Pointer to the object's ELF program header table (`ElfW(Phdr)`).
    pub dlpi_phdr: *const c_void,
    /// Number of entries in `dlpi_phdr`.
    pub dlpi_phnum: u16,
    /// Number of object additions since process start (GNU extension).
    pub dlpi_adds: u64,
    /// Number of object removals since process start (GNU extension).
    pub dlpi_subs: u64,
    /// TLS module ID, if the object has a `PT_TLS` segment (GNU extension).
    pub dlpi_tls_modid: size_t,
    /// Pointer to this thread's TLS data for the object, or NULL (GNU extension).
    pub dlpi_tls_data: *mut c_void,
}

struct PhdrIterState {
    linker_ptr: *const Mutex<Linker>,
    objects: Vec<Arc<DSO>>,
}

extern "C" fn phdr_iter_cleanup(arg: *mut c_void) {
    let state = unsafe { &mut *arg.cast::<PhdrIterState>() };
    // Release all snapshot DSO references before re-acquiring the linker lock
    // so deferred `dlclose` unloads observe true reference counts.
    state.objects.clear();
    let mut to_drop = unsafe { (*state.linker_ptr).lock().end_phdr_iter() };
    // Finish detached DSOs outside the linker mutex: their finalizers run
    // while the link-map entries are still present, then each batch is
    // announced and unmapped under the loader lock. Re-check deferred
    // dependencies whose local-scope references just dropped.
    while !to_drop.is_empty() {
        to_drop = unsafe { complete_unload_batch(&*state.linker_ptr, to_drop) };
    }
}

/// Walks all loaded ELF shared objects (or the main static executable via
/// `AT_PHDR`/`AT_PHNUM`) and invokes `callback` for each object until it
/// returns a non-zero value or all objects have been visited.
///
/// See <https://www.man7.org/linux/man-pages/man3/dl_iterate_phdr.3.html>.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn dl_iterate_phdr(
    callback: Option<
        unsafe extern "C" fn(info: *mut dl_phdr_info, size: size_t, data: *mut c_void) -> c_int,
    >,
    data: *mut c_void,
) -> c_int {
    let Some(cb) = callback else {
        return 0;
    };
    let info_size = core::mem::size_of::<dl_phdr_info>();

    if let Some(tcb) = unsafe { Tcb::current() }
        && !tcb.linker_ptr.is_null()
    {
        // Snapshot DSO references, release the linker lock before calling user
        // code, and register teardown with pthread cleanup so both normal
        // return and `pthread_exit` from inside the callback release the
        // snapshot and finalize deferred unloads outside the linker mutex.
        let mut state = PhdrIterState {
            linker_ptr: tcb.linker_ptr,
            objects: unsafe { (*tcb.linker_ptr).lock().begin_phdr_iter() },
        };
        let mut cleanup_entry =
            CleanupLinkedListEntry::new(phdr_iter_cleanup, (&raw mut state).cast::<c_void>());
        unsafe {
            __relibc_internal_pthread_cleanup_push((&raw mut cleanup_entry).cast::<c_void>());
        }

        let count = state.objects.len() as u64;
        let mut ret = 0;
        for dso in &state.objects {
            let dlpi_addr = if dso.pie { dso.base as usize } else { 0 };
            let mut info = dl_phdr_info {
                dlpi_addr,
                dlpi_name: dso.c_name.as_ptr().cast::<c_char>(),
                dlpi_phdr: dso.phdrs.as_ptr().cast::<c_void>(),
                dlpi_phnum: dso.phdrs.len() as u16,
                dlpi_adds: count,
                dlpi_subs: 0,
                dlpi_tls_modid: dso.tls_module_id,
                dlpi_tls_data: ptr::null_mut(),
            };
            ret = unsafe { cb(&raw mut info, info_size, data) };
            if ret != 0 {
                break;
            }
        }

        unsafe { __relibc_internal_pthread_cleanup_pop(1) };
        return ret;
    }

    // Statically linked executable fallback: report the main image from auxv.
    let phdr = getauxval(AT_PHDR as _);
    let phnum = getauxval(AT_PHNUM as _);
    let phent = getauxval(AT_PHENT as _);
    if phdr != 0 && phnum != 0 {
        let mut dlpi_addr = 0usize;
        if phent as usize == core::mem::size_of::<ProgramHeader>() {
            let phdrs = unsafe {
                core::slice::from_raw_parts(phdr as *const ProgramHeader, phnum as usize)
            };
            for ph in phdrs {
                if ph.p_type(NativeEndian) == PT_PHDR {
                    dlpi_addr = (phdr as usize).wrapping_sub(ph.p_vaddr(NativeEndian) as usize);
                    break;
                }
            }
        }
        let mut info = dl_phdr_info {
            dlpi_addr,
            dlpi_name: c"".as_ptr(),
            dlpi_phdr: phdr as *const c_void,
            dlpi_phnum: phnum as u16,
            dlpi_adds: 1,
            dlpi_subs: 0,
            dlpi_tls_modid: 0,
            dlpi_tls_data: ptr::null_mut(),
        };
        return unsafe { cb(&raw mut info, info_size, data) };
    }

    0
}
