//! `link.h` implementation (`dl_iterate_phdr`).
//!
//! See <https://www.man7.org/linux/man-pages/man3/dl_iterate_phdr.3.html>.

use core::ptr;

use crate::{
    header::{
        elf::{AT_PHDR, AT_PHNUM},
        sys_auxv::getauxval,
    },
    ld_so::tcb::Tcb,
    platform::types::{c_char, c_int, c_void, size_t},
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
        let linker = unsafe { (*tcb.linker_ptr).lock() };
        let mut ret = 0;
        let count = linker.objects().count() as u64;
        for dso in linker.objects() {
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
        return ret;
    }

    // Statically linked executable fallback: report the main image from auxv.
    let phdr = getauxval(AT_PHDR as _);
    let phnum = getauxval(AT_PHNUM as _);
    if phdr != 0 && phnum != 0 {
        let mut info = dl_phdr_info {
            dlpi_addr: 0,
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
