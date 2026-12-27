//! Host harness for the actual loader, linker, dlfcn, object search, fatal
//! formatter and relibc Errno. Only platform errno storage, its message table
//! and io::Error are host adapters.
#![deny(unsafe_op_in_unsafe_fn)]
#![allow(dead_code)]
#![allow(non_camel_case_types)]
#![feature(linkage)]
#![feature(thread_local)]
extern crate alloc;
mod platform {
    pub mod types {
        #[allow(non_camel_case_types)]
        pub type c_int = i32;
        #[allow(non_camel_case_types)]
        pub type c_uint = u32;
        #[allow(non_camel_case_types)]
        pub type off_t = i64;
        #[allow(non_camel_case_types)]
        pub type c_char = core::ffi::c_char;
        pub use core::ffi::c_void;
    }
    use crate::{c_str::CStr, error::Errno, header::sys_stat::stat, out::Out};
    #[allow(non_upper_case_globals)]
    pub static mut environ: *mut *mut types::c_char = core::ptr::null_mut();
    pub struct Sys;
    pub trait Pal {
        fn open(path: CStr, flags: i32, mode: u32) -> Result<i32, Errno>;
        fn fstat(fd: i32, out: Out<stat>) -> Result<(), Errno>;
        fn pread(fd: i32, buf: &mut [u8], offset: i64) -> Result<usize, Errno>;
        fn getpagesize() -> usize;
        unsafe fn mmap(
            addr: *mut types::c_void,
            size: usize,
            prot: i32,
            flags: i32,
            fd: i32,
            off: i64,
        ) -> Result<*mut types::c_void, Errno>;
        unsafe fn mprotect(addr: *mut types::c_void, size: usize, prot: i32) -> Result<(), Errno>;
        unsafe fn munmap(addr: *mut types::c_void, size: usize) -> Result<(), Errno>;
    }
    impl Pal for Sys {
        fn open(path: CStr, _: i32, _: u32) -> Result<i32, Errno> {
            if let Some(result) = crate::linker_tests::with_fs(|fs| fs.open(path.as_str())) {
                return result;
            }
            crate::mapping_tests::step("open")?;
            Ok(42)
        }
        fn fstat(fd: i32, out: Out<stat>) -> Result<(), Errno> {
            if let Some(size) = crate::linker_tests::with_fs(|fs| fs.size(fd)) {
                out.0.st_size = size?;
                return Ok(());
            }
            crate::mapping_tests::step("stat")?;
            out.0.st_size = crate::mapping_tests::STATE.with(|s| s.borrow().size);
            Ok(())
        }
        fn pread(fd: i32, buf: &mut [u8], offset: i64) -> Result<usize, Errno> {
            if let Some(result) = crate::linker_tests::with_fs(|fs| fs.pread(fd, buf, offset)) {
                return result;
            }
            crate::mapping_tests::step("read")?;
            crate::mapping_tests::STATE.with(|s| {
                let mut s = s.borrow_mut();
                if s.interrupts > 0 {
                    s.interrupts -= 1;
                    return Err(Errno(crate::header::errno::EINTR));
                }
                let offset = usize::try_from(offset).unwrap();
                assert_eq!(
                    offset,
                    s.probed.unwrap_or(0),
                    "reads continue where the last ended"
                );
                let size = usize::try_from(s.size).unwrap();
                let count = buf.len().min(s.chunk).min(size.saturating_sub(offset));
                buf[..count].fill(5);
                s.probed = Some(offset + count);
                Ok(count)
            })
        }
        fn getpagesize() -> usize {
            4096
        }
        unsafe fn mmap(
            _: *mut types::c_void,
            size: usize,
            _: i32,
            _: i32,
            fd: i32,
            offset: i64,
        ) -> Result<*mut types::c_void, Errno> {
            if let Some(result) = crate::linker_tests::with_fs(|fs| fs.mmap(size, fd, offset)) {
                return result;
            }
            crate::mapping_tests::step("map")?;
            crate::mapping_tests::STATE.with(|s| {
                let mut s = s.borrow_mut();
                let mut bytes = vec![7; size].into_boxed_slice();
                let ptr = bytes.as_mut_ptr().cast();
                s.mapping = Some(bytes);
                s.mapped_size = size;
                Ok(ptr)
            })
        }
        unsafe fn mprotect(_: *mut types::c_void, _: usize, _: i32) -> Result<(), Errno> {
            if crate::linker_tests::with_fs(|_| ()).is_some() {
                return Ok(());
            }
            crate::mapping_tests::step("mprotect")?;
            Ok(())
        }
        unsafe fn munmap(addr: *mut types::c_void, size: usize) -> Result<(), Errno> {
            if let Some(result) = crate::linker_tests::with_fs(|fs| fs.munmap(addr)) {
                return result;
            }
            crate::mapping_tests::step("unmap")?;
            crate::mapping_tests::STATE.with(|s| {
                let mut s = s.borrow_mut();
                s.mapping = None;
                s.unmapped_size = Some(size);
            });
            Ok(())
        }
    }
    std::thread_local! { pub static ERRNO: core::cell::Cell<i32> = const { core::cell::Cell::new(0) }; }
}
mod header {
    pub mod errno {
        pub const ENOENT: i32 = 2;
        pub const EINTR: i32 = 4;
        pub const EINVAL: i32 = 22;
        pub const EOVERFLOW: i32 = 75;
        pub const STR_ERROR: [&str; 1] = ["Success"];
    }
    pub mod limits {
        pub const PTHREAD_DESTRUCTOR_ITERATIONS: i64 = 4;
    }
    pub mod sys_stat {
        #[derive(Default)]
        #[allow(non_camel_case_types)]
        pub struct stat {
            pub st_size: i64,
        }
    }
    pub mod sys_mman {
        pub const PROT_READ: i32 = 1;
        pub const PROT_WRITE: i32 = 2;
        pub const PROT_EXEC: i32 = 4;
        pub const MAP_PRIVATE: i32 = 2;
        pub const MAP_ANONYMOUS: i32 = 0x20;
        pub const MAP_FIXED_NOREPLACE: i32 = 0x100000;
    }
    pub mod dl_tls {
        #[allow(non_camel_case_types)]
        pub struct dl_tls_index {
            pub ti_module: usize,
            pub ti_offset: usize,
        }
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn __tls_get_addr(_: *mut dl_tls_index) -> *mut core::ffi::c_void {
            core::ptr::null_mut()
        }
    }
    pub mod fcntl {
        pub const O_RDONLY: i32 = 0;
        pub const O_CLOEXEC: i32 = 0;
    }
    pub mod unistd {
        pub const F_OK: i32 = 0;
    }
    pub mod pthread {
        pub(crate) use crate::pthread_cleanup::{
            __relibc_internal_pthread_cleanup_pop, __relibc_internal_pthread_cleanup_push,
            CleanupLinkedListEntry, run_cleanup_handlers as run_destructor_stack,
        };
        pub(crate) use crate::pthread_tls as tls;
    }
}
mod c_str {
    pub use alloc::ffi::CString;

    #[derive(Clone, Copy)]
    pub struct CStr<'a>(pub &'a str);

    impl<'a> CStr<'a> {
        pub fn borrow(string: &'a CString) -> Self {
            Self(core::str::from_utf8(string.as_bytes()).expect("CString is UTF-8"))
        }

        pub unsafe fn from_ptr(ptr: *const core::ffi::c_char) -> Self {
            let bytes = unsafe { core::ffi::CStr::from_ptr(ptr) }.to_bytes();
            Self(unsafe { core::str::from_utf8_unchecked(bytes) })
        }

        pub fn to_bytes(self) -> &'a [u8] {
            self.0.as_bytes()
        }

        pub fn as_str(self) -> &'a str {
            self.0
        }
    }
}
mod out {
    pub struct Out<'a, T>(pub &'a mut T);
    impl<'a, T> Out<'a, T> {
        pub fn from_mut(value: &'a mut T) -> Self {
            Self(value)
        }
    }
}
mod fs {
    pub struct File {
        pub fd: i32,
    }
    impl File {
        pub fn new(fd: i32) -> Self {
            Self { fd }
        }
    }
    impl Drop for File {
        fn drop(&mut self) {
            if crate::linker_tests::with_fs(|fs| fs.close(self.fd)).is_none() {
                crate::mapping_tests::step("close").unwrap();
            }
        }
    }
}
mod io {
    pub use std::io::Error;
}

// `header/pthread/tls.rs` imports its key type from its parent module. Compile
// it at the crate root so its relative `#[path]` matches the other adapters
// here, and re-export it as `header::pthread::tls` for the tests.
pub type c_int = i32;
pub type c_void = core::ffi::c_void;
pub type pthread_key_t = usize;
#[path = "../../crates/relibc/src/header/pthread/cleanup.rs"]
mod pthread_cleanup;
#[path = "../../crates/relibc/src/header/pthread/tls.rs"]
mod pthread_tls;

#[path = "../../crates/relibc/src/error.rs"]
mod error;
#[path = "../../crates/relibc/src/ld_so/load_error.rs"]
mod load_error;

#[path = "../../crates/relibc/src/ld_so/object_search.rs"]
mod object_search;

#[path = "../../crates/relibc/src/ld_so/mmap_file.rs"]
mod mmap_file;

#[path = "../../crates/relibc/src/ld_so/image.rs"]
mod image;

mod tcb {
    use alloc::boxed::Box;
    use alloc::vec::Vec;
    use core::cell::Cell;
    use core::ptr;

    #[derive(Debug, Clone)]
    pub struct Master {
        pub ptr: *const u8,
        pub image_size: usize,
        pub segment_size: usize,
        pub offset: usize,
    }

    #[repr(C)]
    pub struct GenericTcb {
        pub tcb_ptr: *mut u8,
    }

    #[repr(C)]
    pub struct Tcb {
        pub generic: GenericTcb,
        pub dtv_ptr: *mut *mut u8,
        pub dtv_len: usize,
        pub tls_end: *mut u8,
        pub tls_len: usize,
        pub linker_ptr: *const crate::sync::Mutex<crate::linker::Linker>,
        masters: Vec<Master>,
    }

    std::thread_local! {
        static CURRENT: Cell<*mut Tcb> = const { Cell::new(ptr::null_mut()) };
        static MUT_ACCESSES: Cell<usize> = const { Cell::new(0) };
        static PTR_ACCESSES: Cell<usize> = const { Cell::new(0) };
    }

    impl Tcb {
        pub unsafe fn current_ptr() -> Option<*mut Self> {
            PTR_ACCESSES.with(|count| count.set(count.get() + 1));
            let ptr = CURRENT.with(Cell::get);
            (!ptr.is_null()).then_some(ptr)
        }

        pub unsafe fn current_linker_ptr() -> *const crate::sync::Mutex<crate::linker::Linker> {
            let Some(tcb) = (unsafe { Self::current_ptr() }) else {
                return ptr::null();
            };
            unsafe { ptr::addr_of!((*tcb).linker_ptr).read() }
        }

        pub fn reset_access_counts() {
            MUT_ACCESSES.with(|count| count.set(0));
            PTR_ACCESSES.with(|count| count.set(0));
        }

        pub fn mut_access_count() -> usize {
            MUT_ACCESSES.with(Cell::get)
        }

        pub fn ptr_access_count() -> usize {
            PTR_ACCESSES.with(Cell::get)
        }

        pub fn empty_for_test(
            linker_ptr: *const crate::sync::Mutex<crate::linker::Linker>,
        ) -> Self {
            Self {
                generic: GenericTcb {
                    tcb_ptr: ptr::null_mut(),
                },
                dtv_ptr: ptr::null_mut(),
                dtv_len: 0,
                tls_end: ptr::null_mut(),
                tls_len: 0,
                linker_ptr,
                masters: Vec::new(),
            }
        }

        pub fn set_current(tcb: &'static mut Self) {
            CURRENT.with(|current| current.set(ptr::from_mut(tcb)));
        }

        pub fn clear_current() {
            CURRENT.with(|current| current.set(ptr::null_mut()));
        }

        pub unsafe fn new(_size: usize) -> Result<&'static mut Self, crate::load_error::DlError> {
            Ok(Box::leak(Box::new(Self::empty_for_test(ptr::null()))))
        }

        pub unsafe fn current() -> Option<&'static mut Self> {
            MUT_ACCESSES.with(|count| count.set(count.get() + 1));
            let ptr = CURRENT.with(Cell::get);
            if ptr.is_null() {
                None
            } else {
                Some(unsafe { &mut *ptr })
            }
        }

        pub fn setup_dtv(&mut self, n: usize) {
            if self.dtv_ptr.is_null() {
                let mut dtv = alloc::vec![ptr::null_mut(); n];
                self.dtv_ptr = dtv.as_mut_ptr();
                self.dtv_len = dtv.len();
                core::mem::forget(dtv);
            }
        }

        pub fn dtv_mut(&mut self) -> &'static mut [*mut u8] {
            if self.dtv_len == 0 {
                &mut []
            } else {
                unsafe { core::slice::from_raw_parts_mut(self.dtv_ptr, self.dtv_len) }
            }
        }

        pub fn append_masters(&mut self, masters: Vec<Master>) {
            self.masters.extend(masters);
        }

        pub fn copy_masters(&mut self) -> Result<(), crate::load_error::DlError> {
            Ok(())
        }

        pub fn activate(&mut self) {}
    }
}

mod sync {
    use core::{
        cell::Cell,
        ops::{Deref, DerefMut},
    };

    pub mod rwlock {
        pub use spin::RwLock;
    }

    std::thread_local! {
        static LOCK_DEPTH: Cell<usize> = const { Cell::new(0) };
        static ACQUISITIONS: Cell<usize> = const { Cell::new(0) };
    }

    /// Instrumented mutex: records acquisitions and fails instead of spinning
    /// when the loader lock is re-entered on the same thread.
    pub struct Mutex<T: ?Sized> {
        inner: spin::Mutex<T>,
    }

    pub struct MutexGuard<'a, T: ?Sized> {
        inner: spin::MutexGuard<'a, T>,
    }

    impl<T> Mutex<T> {
        pub const fn new(value: T) -> Self {
            Self {
                inner: spin::Mutex::new(value),
            }
        }

        pub fn lock(&self) -> MutexGuard<'_, T> {
            assert_eq!(
                LOCK_DEPTH.with(Cell::get),
                0,
                "loader lock re-entered on the same thread"
            );
            let inner = self.inner.lock();
            LOCK_DEPTH.with(|depth| depth.set(depth.get() + 1));
            ACQUISITIONS.with(|count| count.set(count.get() + 1));
            MutexGuard { inner }
        }

        pub fn try_lock(&self) -> Option<MutexGuard<'_, T>> {
            if LOCK_DEPTH.with(Cell::get) != 0 {
                return None;
            }
            self.inner.try_lock().map(|inner| {
                LOCK_DEPTH.with(|depth| depth.set(depth.get() + 1));
                ACQUISITIONS.with(|count| count.set(count.get() + 1));
                MutexGuard { inner }
            })
        }
    }

    impl<T: ?Sized> Drop for MutexGuard<'_, T> {
        fn drop(&mut self) {
            LOCK_DEPTH.with(|depth| depth.set(depth.get().saturating_sub(1)));
        }
    }

    impl<T: ?Sized> Deref for MutexGuard<'_, T> {
        type Target = T;

        fn deref(&self) -> &Self::Target {
            &self.inner
        }
    }

    impl<T: ?Sized> DerefMut for MutexGuard<'_, T> {
        fn deref_mut(&mut self) -> &mut Self::Target {
            &mut self.inner
        }
    }

    pub fn reset_lock_acquisitions() {
        ACQUISITIONS.with(|count| count.set(0));
    }

    pub fn lock_acquisitions() -> usize {
        ACQUISITIONS.with(Cell::get)
    }

    pub fn is_locked() -> bool {
        LOCK_DEPTH.with(|depth| depth.get() != 0)
    }
}

mod access {
    use crate::error::Errno;

    pub fn accessible(path: &str, _mode: i32) -> Result<(), Errno> {
        crate::linker_tests::accessible(path)
    }
}

mod ld_so {
    pub(crate) use crate::{dso, linker, tcb};
}

#[path = "../../crates/relibc/src/ld_so/linker.rs"]
pub mod linker;

#[path = "../../crates/relibc/src/header/dlfcn/mod.rs"]
mod dlfcn;

#[path = "../../crates/relibc/src/ld_so/debug.rs"]
mod debug;

#[path = "../../crates/relibc/src/ld_so/dso.rs"]
mod dso;

/// How much of an ELF object the loader maps (`image::loaded_len`), on hand-built objects and
/// on this test binary, a real ELF file with section headers after its segments.
mod image_tests {
    use super::{image::loaded_len, mmap_file::PROBE_LEN};
    use object::{
        NativeEndian as E, U16, U32, U64,
        elf::{self, FileHeader64, Ident, ProgramHeader64},
        pod::bytes_of,
        read::elf::{FileHeader as _, ProgramHeader as _},
    };

    const HEADER_SIZE: usize = size_of::<FileHeader64<E>>();
    const SEGMENT_SIZE: usize = size_of::<ProgramHeader64<E>>();

    /// An ELF header at the start of a `len`-byte object, with its program header table at
    /// `phoff` holding `segments` as (type, offset, file size), and four section headers at
    /// the end of the file.
    fn object(phoff: usize, phnum: u16, segments: &[(u32, u64, u64)], len: usize) -> Vec<u8> {
        let u64_of = |n: usize| U64::new(E, u64::try_from(n).unwrap());
        let mut bytes = vec![0; len];
        let header = FileHeader64::<E> {
            e_ident: Ident {
                magic: elf::ELFMAG,
                class: elf::ELFCLASS64,
                data: elf::ELFDATA2LSB,
                version: elf::EV_CURRENT,
                os_abi: elf::ELFOSABI_SYSV,
                abi_version: 0,
                padding: [0; 7],
            },
            e_type: U16::new(E, elf::ET_DYN),
            e_machine: U16::new(E, elf::EM_X86_64),
            e_version: U32::new(E, elf::EV_CURRENT.into()),
            e_entry: U64::new(E, 0),
            e_phoff: u64_of(phoff),
            e_shoff: u64_of(len - 4 * 64),
            e_flags: U32::new(E, 0),
            e_ehsize: U16::new(E, HEADER_SIZE as u16),
            e_phentsize: U16::new(E, SEGMENT_SIZE as u16),
            e_phnum: U16::new(E, phnum),
            e_shentsize: U16::new(E, 64),
            e_shnum: U16::new(E, 4),
            e_shstrndx: U16::new(E, 0),
        };
        bytes[..HEADER_SIZE].copy_from_slice(bytes_of(&header));
        for (i, &(kind, offset, size)) in segments.iter().enumerate() {
            let segment = ProgramHeader64::<E> {
                p_type: U32::new(E, kind),
                p_flags: U32::new(E, elf::PF_R),
                p_offset: U64::new(E, offset),
                p_vaddr: U64::new(E, offset),
                p_paddr: U64::new(E, offset),
                p_filesz: U64::new(E, size),
                p_memsz: U64::new(E, size),
                p_align: U64::new(E, 0x1000),
            };
            let at = phoff + i * SEGMENT_SIZE;
            bytes[at..at + SEGMENT_SIZE].copy_from_slice(bytes_of(&segment));
        }
        bytes
    }

    fn probe(bytes: &[u8]) -> &[u8] {
        &bytes[..bytes.len().min(PROBE_LEN)]
    }

    fn table(segments: &[(u32, u64, u64)]) -> u16 {
        u16::try_from(segments.len()).unwrap()
    }

    #[test]
    fn the_mapping_ends_with_the_last_segment_contents() {
        let segments = [
            (elf::PT_LOAD, 0, 0x2000),
            (elf::PT_LOAD, 0x2000, 0x1800),
            (elf::PT_DYNAMIC, 0x3000, 0x100),
        ];
        let bytes = object(HEADER_SIZE, table(&segments), &segments, 1 << 20);
        assert_eq!(loaded_len(probe(&bytes), bytes.len()), 0x3800);
    }

    #[test]
    fn every_program_header_counts_not_only_load_segments() {
        let segments = [(elf::PT_LOAD, 0, 0x2000), (elf::PT_NOTE, 0x5000, 0x20)];
        let bytes = object(HEADER_SIZE, table(&segments), &segments, 1 << 20);
        assert_eq!(loaded_len(probe(&bytes), bytes.len()), 0x5020);
    }

    #[test]
    fn the_program_header_table_counts_when_it_ends_last() {
        let segments = [(elf::PT_LOAD, 0, 0x100)];
        let bytes = object(0x800, table(&segments), &segments, 1 << 20);
        assert_eq!(loaded_len(probe(&bytes), bytes.len()), 0x800 + SEGMENT_SIZE);
    }

    #[test]
    fn a_segment_past_the_end_of_the_file_maps_only_the_file() {
        let segments = [(elf::PT_LOAD, 0, 0x3800)];
        let bytes = object(HEADER_SIZE, table(&segments), &segments, 0x2000);
        assert_eq!(loaded_len(probe(&bytes), bytes.len()), 0x2000);
    }

    /// Whatever the probe cannot parse maps the whole file, so the full parse reports it.
    #[test]
    fn unparsable_headers_map_the_whole_file() {
        let segments = [(elf::PT_LOAD, 0, 0x2000)];
        let size = 1 << 20;
        let not_elf = vec![0x55; size];
        assert_eq!(loaded_len(probe(&not_elf), size), size);
        let truncated = object(HEADER_SIZE, table(&segments), &segments, size);
        assert_eq!(loaded_len(&truncated[..32], size), size);
        let past_probe = object(PROBE_LEN + HEADER_SIZE, table(&segments), &segments, size);
        assert_eq!(loaded_len(probe(&past_probe), size), size);
        // PN_XNUM: the real count is in section header 0, at the end of the file.
        let extended = object(HEADER_SIZE, elf::PN_XNUM, &segments, size);
        assert_eq!(loaded_len(probe(&extended), size), size);
    }

    /// This test binary is a real ELF object: the mapping ends exactly where its last
    /// program header range or the program header table ends, and before the section
    /// header table.
    #[test]
    fn a_real_object_maps_its_segments_and_not_its_section_headers() {
        let bytes = std::fs::read(std::env::current_exe().unwrap()).unwrap();
        let header = FileHeader64::<E>::parse(&*bytes).unwrap();
        let segments = header.program_headers(E, &*bytes).unwrap();
        let table_end = header.e_phoff(E) + size_of_val(segments) as u64;
        let expected = segments
            .iter()
            .map(|segment| {
                let (offset, size) = segment.file_range(E);
                offset + size
            })
            .fold(table_end, u64::max);
        let len = u64::try_from(loaded_len(probe(&bytes), bytes.len())).unwrap();
        assert_eq!(len, expected);
        let shoff = header.e_shoff(E);
        assert!(
            len <= shoff && shoff < bytes.len() as u64,
            "{len:#x} {shoff:#x}"
        );
    }
}

mod mapping_tests {
    use super::{
        c_str::CStr,
        error::Errno,
        load_error::ObjectIoOperation,
        mmap_file::{MmapFile, PROBE_LEN},
    };
    use std::cell::RefCell;
    pub struct State {
        pub fail: Option<&'static str>,
        pub size: i64,
        pub calls: Vec<&'static str>,
        pub mapping: Option<Box<[u8]>>,
        /// How far into the file the probe has read.
        pub probed: Option<usize>,
        /// How many reads fail with `EINTR` before one succeeds.
        pub interrupts: usize,
        /// The most one read returns.
        pub chunk: usize,
        /// Length of the last mapping made by `Sys::mmap`.
        pub mapped_size: usize,
        /// Length passed to the last `Sys::munmap`, if any.
        pub unmapped_size: Option<usize>,
    }
    std::thread_local! { pub static STATE: RefCell<State> = const { RefCell::new(State { fail: None, size: 16, calls: Vec::new(), mapping: None, probed: None, interrupts: 0, chunk: usize::MAX, mapped_size: 0, unmapped_size: None }) }; }
    pub fn step(operation: &'static str) -> Result<(), Errno> {
        STATE.with(|s| {
            let mut s = s.borrow_mut();
            s.calls.push(operation);
            if s.fail == Some(operation) {
                Err(Errno(12))
            } else {
                Ok(())
            }
        })
    }
    pub(crate) fn reset(fail: Option<&'static str>, size: i64) {
        STATE.with(|s| {
            *s.borrow_mut() = State {
                fail,
                size,
                calls: vec![],
                mapping: None,
                probed: None,
                interrupts: 0,
                chunk: usize::MAX,
                mapped_size: 0,
                unmapped_size: None,
            }
        });
    }
    /// Maps the whole file, as for an object whose headers could not be parsed.
    fn whole(_: &[u8], size: usize) -> usize {
        size
    }
    #[test]
    fn failed_operations_keep_errno_and_close_only_owned_descriptors() {
        let _lock = crate::LOADER_TEST_LOCK.lock().unwrap();
        for (fail, operation, calls) in [
            ("open", ObjectIoOperation::Open, vec!["open"]),
            (
                "stat",
                ObjectIoOperation::Stat,
                vec!["open", "stat", "close"],
            ),
            (
                "read",
                ObjectIoOperation::Read,
                vec!["open", "stat", "read", "close"],
            ),
            (
                "map",
                ObjectIoOperation::Map { size: 16 },
                vec!["open", "stat", "read", "map", "close"],
            ),
        ] {
            reset(Some(fail), 16);
            let error = MmapFile::open(CStr("/lib/test.so"), 0, whole)
                .err()
                .unwrap();
            assert_eq!(error.operation, operation);
            assert_eq!(error.source.0, 12);
            STATE.with(|s| assert_eq!(s.borrow().calls, calls));
        }
    }
    #[test]
    fn invalid_file_size_is_typed_and_closes_the_descriptor() {
        let _lock = crate::LOADER_TEST_LOCK.lock().unwrap();
        reset(None, -1);
        let error = MmapFile::open(CStr("/lib/test.so"), 0, whole)
            .err()
            .unwrap();
        assert_eq!(error.operation, ObjectIoOperation::Stat);
        assert_eq!(error.source.0, 75);
        STATE.with(|s| assert_eq!(s.borrow().calls, ["open", "stat", "close"]));
    }
    #[test]
    fn successful_mapping_keeps_descriptor_until_after_unmap() {
        let _lock = crate::LOADER_TEST_LOCK.lock().unwrap();
        reset(None, 16);
        let map = MmapFile::open(CStr("/lib/test.so"), 0, whole).unwrap();
        assert_eq!(map.data(), [7; 16]);
        STATE.with(|s| assert_eq!(s.borrow().calls, ["open", "stat", "read", "map"]));
        drop(map);
        STATE.with(|s| {
            assert_eq!(
                s.borrow().calls,
                ["open", "stat", "read", "map", "unmap", "close"]
            )
        });
    }
    /// Only the start of the file the caller asks for is mapped, decided from the
    /// file's first `PROBE_LEN` bytes, so a large tail (debug info) is never mapped.
    #[test]
    fn only_the_needed_start_of_the_file_is_mapped() {
        let _lock = crate::LOADER_TEST_LOCK.lock().unwrap();
        reset(None, 1 << 30);
        let map = MmapFile::open(CStr("/lib/test.so"), 0, |probe, size| {
            assert_eq!(probe, [5; PROBE_LEN]);
            assert_eq!(size, 1 << 30);
            100
        })
        .unwrap();
        assert_eq!(map.data().len(), 100);
        STATE.with(|s| assert_eq!(s.borrow().probed, Some(PROBE_LEN)));
    }
    /// An interrupted read (`EINTR`, which a scheme returns when the kernel cancels a call
    /// whose context was woken) is retried, and short reads continue until the probe is
    /// full, so neither makes a library fail to load.
    #[test]
    fn interrupted_and_short_reads_still_fill_the_probe() {
        let _lock = crate::LOADER_TEST_LOCK.lock().unwrap();
        reset(None, 1 << 20);
        STATE.with(|s| {
            let mut s = s.borrow_mut();
            s.interrupts = 2;
            s.chunk = 1000;
        });
        let map = MmapFile::open(CStr("/lib/test.so"), 0, |probe, _| {
            assert_eq!(probe, [5; PROBE_LEN]);
            64
        })
        .unwrap();
        assert_eq!(map.data().len(), 64);
        STATE.with(|s| {
            let s = s.borrow();
            assert_eq!(s.probed, Some(PROBE_LEN));
            // Two interrupted reads, then five short ones (4 x 1000 + 96 bytes).
            assert_eq!(s.calls.iter().filter(|&&c| c == "read").count(), 7);
        });
    }
    /// A file shorter than the probe is read only to its end, and an answer beyond
    /// the file's length maps the whole file rather than past its end.
    #[test]
    fn short_files_are_probed_and_mapped_to_their_end() {
        let _lock = crate::LOADER_TEST_LOCK.lock().unwrap();
        reset(None, 16);
        let map = MmapFile::open(CStr("/lib/test.so"), 0, |probe, _| {
            assert_eq!(probe.len(), 16);
            usize::MAX
        })
        .unwrap();
        assert_eq!(map.data().len(), 16);
        STATE.with(|s| assert_eq!(s.borrow().probed, Some(16)));
    }
}

/// Serializes tests that mutate the process-wide `_r_debug` link map or
/// `GLOBAL_SCOPE`.
static LOADER_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Loading and ownership checks for the actual `DSO::new` path: failed loads
/// release the segment mapping and leave no `_r_debug` link-map entry, while a
/// successful load registers one until the DSO drops.
mod dso_tests {
    use super::{
        LOADER_TEST_LOCK,
        debug::_r_debug,
        dso::DSO,
        load_error::LoadError,
        mapping_tests::{STATE, reset},
    };
    use object::{
        NativeEndian as E, U16, U32, U64,
        elf::{self, Dyn64, FileHeader64, HashHeader, Ident, ProgramHeader64},
        pod::bytes_of,
    };

    const PAGE: usize = 0x1000;
    const HEADER_SIZE: usize = size_of::<FileHeader64<E>>();
    const PHDR_SIZE: usize = size_of::<ProgramHeader64<E>>();

    fn header(phnum: u16) -> FileHeader64<E> {
        FileHeader64::<E> {
            e_ident: Ident {
                magic: elf::ELFMAG,
                class: elf::ELFCLASS64,
                data: elf::ELFDATA2LSB,
                version: elf::EV_CURRENT,
                os_abi: elf::ELFOSABI_SYSV,
                abi_version: 0,
                padding: [0; 7],
            },
            e_type: U16::new(E, elf::ET_DYN),
            e_machine: U16::new(E, elf::EM_X86_64),
            e_version: U32::new(E, elf::EV_CURRENT.into()),
            e_entry: U64::new(E, 0),
            e_phoff: U64::new(E, HEADER_SIZE as u64),
            e_shoff: U64::new(E, 0),
            e_flags: U32::new(E, 0),
            e_ehsize: U16::new(E, HEADER_SIZE as u16),
            e_phentsize: U16::new(E, PHDR_SIZE as u16),
            e_phnum: U16::new(E, phnum),
            e_shentsize: U16::new(E, 0),
            e_shnum: U16::new(E, 0),
            e_shstrndx: U16::new(E, 0),
        }
    }

    fn phdr(
        kind: u32,
        offset: u64,
        vaddr: u64,
        filesz: u64,
        memsz: u64,
        align: u64,
    ) -> ProgramHeader64<E> {
        ProgramHeader64::<E> {
            p_type: U32::new(E, kind),
            p_flags: U32::new(E, elf::PF_R | elf::PF_W),
            p_offset: U64::new(E, offset),
            p_vaddr: U64::new(E, vaddr),
            p_paddr: U64::new(E, vaddr),
            p_filesz: U64::new(E, filesz),
            p_memsz: U64::new(E, memsz),
            p_align: U64::new(E, align),
        }
    }

    fn put(bytes: &mut [u8], offset: usize, data: &[u8]) {
        bytes[offset..offset + data.len()].copy_from_slice(data);
    }

    /// An object whose only load segment extends past the file, so copying fails
    /// after the anonymous mapping has been made.
    fn truncated_object() -> Vec<u8> {
        let mut bytes = vec![0; 0x400];
        put(&mut bytes, 0, bytes_of(&header(1)));
        put(
            &mut bytes,
            HEADER_SIZE,
            bytes_of(&phdr(
                elf::PT_LOAD,
                PAGE as u64,
                0,
                PAGE as u64 * 2,
                PAGE as u64 * 2,
                PAGE as u64,
            )),
        );
        bytes
    }

    /// A minimal PIE with one load segment and a dynamic section naming a
    /// one-entry SysV hash table, an empty string table and a null symbol.
    fn loadable_object() -> Vec<u8> {
        let mut bytes = vec![0; 0x200];
        put(&mut bytes, 0, bytes_of(&header(2)));
        put(
            &mut bytes,
            HEADER_SIZE,
            bytes_of(&phdr(elf::PT_LOAD, 0, 0, 0x200, 0x200, PAGE as u64)),
        );
        let dynamic = 0x140;
        let dyn_size = 6 * size_of::<Dyn64<E>>();
        put(
            &mut bytes,
            HEADER_SIZE + PHDR_SIZE,
            bytes_of(&phdr(
                elf::PT_DYNAMIC,
                dynamic as u64,
                dynamic as u64,
                dyn_size as u64,
                dyn_size as u64,
                8,
            )),
        );
        let hash = HashHeader::<E> {
            bucket_count: U32::new(E, 1),
            chain_count: U32::new(E, 1),
        };
        put(&mut bytes, 0x100, bytes_of(&hash));
        let entries = [
            (elf::DT_HASH, 0x100u64),
            (elf::DT_STRTAB, 0x110),
            (elf::DT_STRSZ, 1),
            (elf::DT_SYMTAB, 0x120),
            (elf::DT_SYMENT, size_of::<elf::Sym64<E>>() as u64),
            (elf::DT_NULL, 0),
        ];
        for (i, &(tag, value)) in entries.iter().enumerate() {
            let entry = Dyn64::<E> {
                d_tag: U64::new(E, tag.into()),
                d_val: U64::new(E, value),
            };
            put(
                &mut bytes,
                dynamic + i * size_of::<Dyn64<E>>(),
                bytes_of(&entry),
            );
        }
        bytes
    }

    #[test]
    fn failed_load_after_mmap_unmaps_segments_and_has_no_debug_entry() {
        let _guard = LOADER_TEST_LOCK.lock().unwrap();
        reset(None, 0);
        assert!(_r_debug.lock().is_empty());
        let error = DSO::new(
            "/lib/truncated.so",
            &truncated_object(),
            None,
            true,
            2,
            1,
            0,
        )
        .err()
        .expect("a truncated segment must fail the load");
        assert!(matches!(
            error,
            LoadError::SegmentOutsideFile { ref range } if range == &(PAGE..PAGE * 3)
        ));
        assert!(
            _r_debug.lock().is_empty(),
            "failed load left a link-map entry"
        );
        STATE.with(|s| {
            let s = s.borrow();
            assert_eq!(s.calls, ["map", "unmap"]);
            assert_eq!(s.mapped_size, PAGE * 2);
            assert_eq!(s.unmapped_size, Some(PAGE * 2));
            assert!(s.mapping.is_none(), "segment mapping was not released");
        });
    }

    #[test]
    fn successful_load_registers_debug_entry_until_drop() {
        let _guard = LOADER_TEST_LOCK.lock().unwrap();
        reset(None, 0);
        assert!(_r_debug.lock().is_empty());
        let (dso, tls, phdrs) =
            DSO::new("/lib/minimal.so", &loadable_object(), None, true, 2, 1, 0)
                .expect("the minimal PIE is loadable");
        assert!(tls.is_none());
        assert_eq!(phdrs.len(), 2);
        assert!(
            !_r_debug.lock().is_empty(),
            "successful load was not registered"
        );
        STATE.with(|s| {
            let s = s.borrow();
            assert_eq!(s.calls, ["map"]);
            assert!(s.mapping.is_some());
        });
        drop(dso);
        assert!(
            _r_debug.lock().is_empty(),
            "dropping the DSO left a link-map entry"
        );
        STATE.with(|s| {
            let s = s.borrow();
            assert_eq!(s.calls, ["map", "unmap"]);
            assert_eq!(s.unmapped_size, Some(PAGE));
            assert!(s.mapping.is_none());
        });
    }

    #[test]
    fn failed_load_from_caller_mapped_base_does_not_unmap_it() {
        let _guard = LOADER_TEST_LOCK.lock().unwrap();
        reset(None, 0);
        let mut backing = vec![0u8; PAGE * 2];
        let base = backing.as_mut_ptr() as usize;
        let error = DSO::new(
            "/lib/borrowed.so",
            &truncated_object(),
            Some(base),
            true,
            2,
            1,
            0,
        )
        .err()
        .expect("the borrowed image has no dynamic segment");
        assert!(matches!(error, LoadError::NoDynamicSegment));
        assert!(_r_debug.lock().is_empty());
        STATE.with(|s| {
            let s = s.borrow();
            assert!(
                s.calls.is_empty(),
                "caller-owned base must not be unmapped: {:?}",
                s.calls
            );
            assert!(s.mapping.is_none());
        });
    }
}

/// End-to-end loader checks with real `dlopen`/`dlsym`/`dlclose`, the actual
/// `Linker`, `DSO`, `_r_debug` and a host filesystem holding hand-built ELF
/// objects.
mod linker_tests {
    use super::{
        LOADER_TEST_LOCK,
        debug::{_dl_debug_state, _r_debug, RTLDState},
        dlfcn::{RTLD_DEFAULT, RTLD_GLOBAL, RTLD_LOCAL, RTLD_NOW, dlclose, dlerror, dlopen, dlsym},
        dso::DSO,
        error::Errno,
        header::errno::ENOENT,
        linker::{Config, GLOBAL_SCOPE, Linker, Me, Scope, complete_unload_batch},
        tcb::Tcb,
    };
    use alloc::{boxed::Box, collections::BTreeMap, sync::Arc, vec, vec::Vec};
    use core::{ffi::c_void, mem::size_of, ptr, sync::atomic::Ordering};
    use object::{
        NativeEndian as E, U16, U32, U64,
        elf::{self, Dyn64, FileHeader64, HashHeader, Ident, ProgramHeader64, Sym64},
        pod::bytes_of,
    };
    use std::sync::{Mutex as StdMutex, MutexGuard};

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum UnloadEvent {
        Fini {
            tag: &'static str,
            base: usize,
            link_map_present: bool,
            state: RTLDState,
            mapped: bool,
            loader_lock_held: bool,
            lock_acquisitions: usize,
        },
        Debug {
            state: RTLDState,
            empty: bool,
        },
        Unmap {
            addr: usize,
        },
        KeyDtor {
            base: usize,
            value: usize,
            mapped: bool,
            link_map_present: bool,
        },
    }

    /// Records and filesystem queries are process-global so a test can observe
    /// worker threads that exit via `pthread_exit`. `LOADER_TEST_LOCK`
    /// serializes every test that touches them.
    static FS: StdMutex<Option<HostFs>> = StdMutex::new(None);
    static DEBUG_EVENTS: StdMutex<Vec<(RTLDState, bool)>> = StdMutex::new(Vec::new());
    static INJECT_LOAD_ON_RT_DELETE: core::sync::atomic::AtomicBool =
        core::sync::atomic::AtomicBool::new(false);
    static FINI_BASES: StdMutex<Vec<(&'static str, usize)>> = StdMutex::new(Vec::new());
    static UNLOAD_TIMELINE: StdMutex<Vec<UnloadEvent>> = StdMutex::new(Vec::new());
    static KEY_PLUGIN_BASE: core::sync::atomic::AtomicUsize =
        core::sync::atomic::AtomicUsize::new(0);
    static KEY_SENTINEL: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);
    static KEY_PLUGIN_KEY: core::sync::atomic::AtomicUsize =
        core::sync::atomic::AtomicUsize::new(usize::MAX);
    static KEY_CLOSE_PLUGIN_KEY: core::sync::atomic::AtomicUsize =
        core::sync::atomic::AtomicUsize::new(usize::MAX);
    static KEY_CLOSE_TWO_KEY: core::sync::atomic::AtomicUsize =
        core::sync::atomic::AtomicUsize::new(usize::MAX);
    static KEY_CLOSE_TWO_PLUGIN: core::sync::atomic::AtomicUsize =
        core::sync::atomic::AtomicUsize::new(0);
    static KEY_CLOSE_TWO_SECOND: core::sync::atomic::AtomicUsize =
        core::sync::atomic::AtomicUsize::new(0);
    static DEFERRED_QUEUE_CAPACITY_AFTER_RELEASE: core::sync::atomic::AtomicUsize =
        core::sync::atomic::AtomicUsize::new(usize::MAX);

    fn lock<T>(mutex: &StdMutex<T>) -> MutexGuard<'_, T> {
        mutex
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Host filesystem and mapping table used by the real loader during these
    /// tests: files are matched by basename, descriptors and mappings are kept
    /// per thread so several loaded objects can coexist.
    pub(crate) struct HostFs {
        files: Vec<(&'static str, Vec<u8>)>,
        fds: BTreeMap<i32, usize>,
        mappings: Vec<Box<[u8]>>,
        next_fd: i32,
    }

    impl HostFs {
        fn new(files: &[(&'static str, Vec<u8>)]) -> Self {
            Self {
                files: files.to_vec(),
                fds: BTreeMap::new(),
                mappings: Vec::new(),
                next_fd: 100,
            }
        }

        fn index(&self, path: &str) -> Option<usize> {
            let name = path.rsplit('/').next().unwrap_or(path);
            self.files.iter().position(|(file, _)| *file == name)
        }

        pub(crate) fn is_mapped(&self, addr: usize) -> bool {
            self.mappings
                .iter()
                .any(|mapping| mapping.as_ptr() as usize == addr)
        }

        pub(crate) fn accessible(&self, path: &str) -> Result<(), Errno> {
            if self.index(path).is_some() {
                Ok(())
            } else {
                Err(Errno(ENOENT))
            }
        }

        pub(crate) fn open(&mut self, path: &str) -> Result<i32, Errno> {
            let index = self.index(path).ok_or(Errno(ENOENT))?;
            let fd = self.next_fd;
            self.next_fd += 1;
            self.fds.insert(fd, index);
            Ok(fd)
        }

        pub(crate) fn close(&mut self, fd: i32) {
            self.fds.remove(&fd);
        }

        pub(crate) fn size(&self, fd: i32) -> Result<i64, Errno> {
            let index = *self.fds.get(&fd).ok_or(Errno(ENOENT))?;
            Ok(self.files[index].1.len() as i64)
        }

        pub(crate) fn pread(&self, fd: i32, buf: &mut [u8], offset: i64) -> Result<usize, Errno> {
            let index = *self.fds.get(&fd).ok_or(Errno(ENOENT))?;
            let data = &self.files[index].1;
            let offset = usize::try_from(offset).unwrap();
            if offset >= data.len() {
                return Ok(0);
            }
            let count = buf.len().min(data.len() - offset);
            buf[..count].copy_from_slice(&data[offset..offset + count]);
            Ok(count)
        }

        pub(crate) fn mmap(
            &mut self,
            size: usize,
            fd: i32,
            offset: i64,
        ) -> Result<*mut c_void, Errno> {
            let mut bytes = vec![0u8; size].into_boxed_slice();
            if fd >= 0 {
                let index = *self.fds.get(&fd).ok_or(Errno(ENOENT))?;
                let data = &self.files[index].1;
                let offset = usize::try_from(offset).unwrap();
                if offset < data.len() {
                    let count = size.min(data.len() - offset);
                    bytes[..count].copy_from_slice(&data[offset..offset + count]);
                }
            }
            let ptr = bytes.as_mut_ptr().cast();
            self.mappings.push(bytes);
            Ok(ptr)
        }

        pub(crate) fn munmap(&mut self, addr: *mut c_void) -> Result<(), Errno> {
            let position = self
                .mappings
                .iter()
                .position(|mapping| mapping.as_ptr().cast::<c_void>() == addr);
            match position {
                Some(index) => {
                    self.mappings.remove(index);
                    lock(&UNLOAD_TIMELINE).push(UnloadEvent::Unmap {
                        addr: addr as usize,
                    });
                    Ok(())
                }
                None => Err(Errno(22)),
            }
        }
    }

    pub(crate) fn with_fs<R>(f: impl FnOnce(&mut HostFs) -> R) -> Option<R> {
        lock(&FS).as_mut().map(f)
    }

    pub(crate) fn accessible(path: &str) -> Result<(), Errno> {
        with_fs(|fs| fs.accessible(path)).unwrap_or(Err(Errno(ENOENT)))
    }

    extern "C" fn record_debug_event() {
        let (state, empty) = {
            let debug = _r_debug.lock();
            (debug.state, debug.is_empty())
        };
        lock(&DEBUG_EVENTS).push((state, empty));
        lock(&UNLOAD_TIMELINE).push(UnloadEvent::Debug { state, empty });
        if state == RTLDState::RtDelete {
            assert_loader_lock_held();
            if INJECT_LOAD_ON_RT_DELETE.load(Ordering::SeqCst) {
                // An unload rendezvous must hold the loader lock, so a real
                // load cannot start here. Prove that, then simulate one
                // starting anyway to check the state check that backs up the
                // lock.
                let mut debug = _r_debug.lock();
                debug.state = RTLDState::RtAdd;
                let empty = debug.is_empty();
                lock(&DEBUG_EVENTS).push((RTLDState::RtAdd, empty));
            }
        }
    }

    fn assert_loader_lock_held() {
        let linker_ptr = unsafe { Tcb::current_linker_ptr() };
        assert!(!linker_ptr.is_null(), "test thread has a linker");
        let linker = unsafe { &*linker_ptr };
        assert!(
            linker.try_lock().is_none(),
            "unload debugger rendezvous must hold the loader lock"
        );
    }

    /// Installs a recording rendezvous hook and restores `_dl_debug_state` on drop.
    struct DebugRecorder;

    impl DebugRecorder {
        fn install() -> Self {
            lock(&DEBUG_EVENTS).clear();
            _r_debug.lock().r_brk = record_debug_event;
            Self
        }

        fn install_interleaving() -> Self {
            let recorder = Self::install();
            INJECT_LOAD_ON_RT_DELETE.store(true, Ordering::SeqCst);
            recorder
        }
    }

    impl Drop for DebugRecorder {
        fn drop(&mut self) {
            INJECT_LOAD_ON_RT_DELETE.store(false, Ordering::SeqCst);
            _r_debug.lock().r_brk = _dl_debug_state;
        }
    }

    fn clear_debug_events() {
        lock(&DEBUG_EVENTS).clear();
    }

    fn debug_events() -> Vec<(RTLDState, bool)> {
        lock(&DEBUG_EVENTS).clone()
    }

    fn clear_unload_timeline() {
        lock(&UNLOAD_TIMELINE).clear();
    }

    fn unload_timeline() -> Vec<UnloadEvent> {
        lock(&UNLOAD_TIMELINE).clone()
    }

    fn set_fini_base(tag: &'static str, base: usize) {
        let mut bases = lock(&FINI_BASES);
        bases.retain(|(name, _)| *name != tag);
        bases.push((tag, base));
    }

    fn observe_fini(tag: &'static str) {
        let base = lock(&FINI_BASES)
            .iter()
            .find(|(name, _)| *name == tag)
            .map(|(_, base)| *base)
            .expect("finalizer test registered the DSO base");
        let (link_map_present, state) = {
            let debug = _r_debug.lock();
            (debug.contains(base), debug.state)
        };
        let mapped = with_fs(|fs| fs.is_mapped(base)).unwrap_or(false);
        let loader_lock_held = super::sync::is_locked();
        let lock_acquisitions = super::sync::lock_acquisitions();
        lock(&UNLOAD_TIMELINE).push(UnloadEvent::Fini {
            tag,
            base,
            link_map_present,
            state,
            mapped,
            loader_lock_held,
            lock_acquisitions,
        });
    }

    unsafe extern "C" {
        fn pthread_create(
            thread: *mut usize,
            attr: *const c_void,
            start: unsafe extern "C" fn(*mut c_void) -> *mut c_void,
            arg: *mut c_void,
        ) -> core::ffi::c_int;
        fn pthread_join(thread: usize, retval: *mut *mut c_void) -> core::ffi::c_int;
        fn syscall(number: core::ffi::c_long, ...) -> core::ffi::c_long;
    }

    #[cfg(target_arch = "x86_64")]
    const SYS_EXIT: core::ffi::c_long = 60;
    #[cfg(target_arch = "aarch64")]
    const SYS_EXIT: core::ffi::c_long = 93;
    #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
    compile_error!("define SYS_EXIT for this host architecture");

    /// Emulates relibc's `pthread_exit` on a worker thread: mark the thread as
    /// exiting, run registered relibc cleanup handlers, then the pthread key
    /// destructor passes (which release any unload batches deferred during
    /// thread exit), and terminate the OS thread with the `exit` syscall
    /// without unwinding Rust frames or dropping stack locals.
    unsafe fn exit_thread_without_unwinding() -> ! {
        super::linker::begin_thread_exit();
        unsafe { super::header::pthread::run_destructor_stack() };
        unsafe { super::header::pthread::tls::run_all_destructors() };
        DEFERRED_QUEUE_CAPACITY_AFTER_RELEASE.store(
            super::linker::deferred_exit_unload_queue_capacity(),
            Ordering::SeqCst,
        );
        unsafe { syscall(SYS_EXIT, 0) };
        unreachable!("SYS_exit does not return")
    }

    unsafe extern "C" fn fini_single() {
        observe_fini("libfini.so");
    }

    unsafe extern "C" fn fini_a() {
        observe_fini("liba.so");
    }

    unsafe extern "C" fn fini_b() {
        observe_fini("libb.so");
    }

    /// A later destructor in a batch that exits the worker thread mid-unload.
    unsafe extern "C" fn fini_b_exit() {
        observe_fini("libb.so");
        unsafe { exit_thread_without_unwinding() }
    }

    unsafe extern "C" fn fini_helper() {
        observe_fini("libhelper.so");
    }

    /// A dependency finalizer that exits the worker thread through the
    /// production `pthread_exit` sequence from inside deferred release.
    unsafe extern "C" fn fini_helper_exit() {
        observe_fini("libhelper.so");
        unsafe { exit_thread_without_unwinding() }
    }

    unsafe extern "C" fn fini_plugin() {
        observe_fini("libplugin.so");
    }

    /// A plugin finalizer that exits the worker thread mid-unload.
    unsafe extern "C" fn fini_plugin_exit() {
        observe_fini("libplugin.so");
        unsafe { exit_thread_without_unwinding() }
    }

    unsafe extern "C" fn fini_other() {
        observe_fini("libother.so");
    }

    unsafe extern "C" fn fini_shared() {
        observe_fini("libshared.so");
    }

    /// A dependency finalizer that registers a pthread key value whose
    /// destructor lives in this library and returns normally.
    unsafe extern "C" fn fini_helper_set_key() {
        observe_fini("libhelper.so");
        let key = KEY_PLUGIN_KEY.load(Ordering::SeqCst);
        assert_ne!(key, usize::MAX, "the test must create a pthread key");
        let sentinel = KEY_SENTINEL.load(Ordering::SeqCst) as *const c_void;
        let result = unsafe { super::header::pthread::tls::pthread_setspecific(key, sentinel) };
        assert_eq!(result, 0, "pthread_setspecific failed in helper finalizer");
    }

    /// A leaf dependency finalizer that exits the thread through `pthread_exit`
    /// after an earlier dependency in the chain has already been unmapped.
    unsafe extern "C" fn fini_leaf_exit() {
        observe_fini("libleaf.so");
        unsafe { exit_thread_without_unwinding() }
    }

    unsafe extern "C" fn fini_second() {
        observe_fini("libsecond.so");
    }

    /// A pthread key destructor implemented "in" an unloaded library. Records
    /// whether its library was still mapped and registered with `_r_debug` when
    /// thread teardown called it.
    extern "C" fn key_destructor_in_plugin(value: *mut c_void) {
        let base = KEY_PLUGIN_BASE.load(Ordering::SeqCst);
        let mapped = with_fs(|fs| fs.is_mapped(base)).unwrap_or(false);
        let link_map_present = _r_debug.lock().contains(base);
        lock(&UNLOAD_TIMELINE).push(UnloadEvent::KeyDtor {
            base,
            value: value as usize,
            mapped,
            link_map_present,
        });
    }

    /// A pthread key destructor that owns the worker's only handle to the
    /// plugin and closes it through `dlclose`.
    extern "C" fn key_destructor_closes_plugin(value: *mut c_void) {
        let base = KEY_PLUGIN_BASE.load(Ordering::SeqCst);
        let mapped = with_fs(|fs| fs.is_mapped(base)).unwrap_or(false);
        let link_map_present = _r_debug.lock().contains(base);
        lock(&UNLOAD_TIMELINE).push(UnloadEvent::KeyDtor {
            base,
            value: value as usize,
            mapped,
            link_map_present,
        });
        assert_eq!(
            unsafe { dlclose(value) },
            0,
            "closing the plugin handle from the key destructor failed"
        );
    }

    /// A pthread key destructor that closes two independent library handles
    /// while the thread is exiting. Each close defers a separate unload batch;
    /// the first batch's dependency finalizer exits the thread, and the second
    /// batch must still be released rather than stranded.
    extern "C" fn key_destructor_closes_two_plugins(_value: *mut c_void) {
        let plugin_handle = KEY_CLOSE_TWO_PLUGIN.swap(0, Ordering::SeqCst) as *mut c_void;
        let second_handle = KEY_CLOSE_TWO_SECOND.swap(0, Ordering::SeqCst) as *mut c_void;
        assert!(!plugin_handle.is_null(), "the plugin handle was not stored");
        assert!(!second_handle.is_null(), "the second handle was not stored");
        assert_eq!(
            unsafe { dlclose(plugin_handle) },
            0,
            "closing the plugin handle from the key destructor failed"
        );
        assert_eq!(
            unsafe { dlclose(second_handle) },
            0,
            "closing the second handle from the key destructor failed"
        );
    }

    /// A plugin finalizer that sets a non-null pthread key value whose
    /// destructor is implemented in the plugin, then exits the worker thread
    /// through the production `pthread_exit` sequence.
    unsafe extern "C" fn fini_plugin_set_key_and_exit() {
        observe_fini("libplugin.so");
        let key = KEY_PLUGIN_KEY.load(Ordering::SeqCst);
        assert_ne!(key, usize::MAX, "the test must create a pthread key");
        let sentinel = KEY_SENTINEL.load(Ordering::SeqCst) as *const c_void;
        let result = unsafe { super::header::pthread::tls::pthread_setspecific(key, sentinel) };
        assert_eq!(result, 0, "pthread_setspecific failed in the finalizer");
        unsafe { exit_thread_without_unwinding() }
    }

    fn global_scope_empty() -> bool {
        match *GLOBAL_SCOPE.read() {
            Scope::Global { ref objs } => objs.is_empty(),
            _ => unreachable!(),
        }
    }

    struct LoaderFixture {
        linker: &'static super::sync::Mutex<Linker>,
    }

    impl Drop for LoaderFixture {
        fn drop(&mut self) {
            Tcb::clear_current();
            *lock(&FS) = None;
        }
    }

    fn setup_loader(files: &[(&'static str, Vec<u8>)]) -> LoaderFixture {
        *lock(&FS) = Some(HostFs::new(files));
        let linker = Linker::new(
            Me {
                base: ptr::null(),
                phdrs: &[],
                dyns: &[],
            },
            Config::default(),
        );
        let linker: &'static super::sync::Mutex<Linker> =
            Box::leak(Box::new(super::sync::Mutex::new(linker)));
        let tcb = Box::leak(Box::new(Tcb::empty_for_test(linker as *const _)));
        Tcb::set_current(tcb);
        LoaderFixture { linker }
    }

    fn open_library(name: &'static core::ffi::CStr, flags: i32) -> *mut c_void {
        let handle = unsafe { dlopen(name.as_ptr(), flags) };
        if handle.is_null() {
            let error = dlerror();
            let message = if error.is_null() {
                None
            } else {
                Some(unsafe { core::ffi::CStr::from_ptr(error) })
            };
            eprintln!("dlopen({name:?}) failed: {message:?}");
        }
        handle
    }

    const PAGE: usize = 0x1000;
    const HEADER_SIZE: usize = size_of::<FileHeader64<E>>();
    const PHDR_SIZE: usize = size_of::<ProgramHeader64<E>>();
    const DYN_SIZE: usize = size_of::<Dyn64<E>>();
    const SYM_SIZE: usize = size_of::<Sym64<E>>();

    fn put(bytes: &mut [u8], offset: usize, data: &[u8]) {
        bytes[offset..offset + data.len()].copy_from_slice(data);
    }

    fn header(phnum: u16) -> FileHeader64<E> {
        FileHeader64::<E> {
            e_ident: Ident {
                magic: elf::ELFMAG,
                class: elf::ELFCLASS64,
                data: elf::ELFDATA2LSB,
                version: elf::EV_CURRENT,
                os_abi: elf::ELFOSABI_SYSV,
                abi_version: 0,
                padding: [0; 7],
            },
            e_type: U16::new(E, elf::ET_DYN),
            e_machine: U16::new(E, elf::EM_X86_64),
            e_version: U32::new(E, elf::EV_CURRENT.into()),
            e_entry: U64::new(E, 0),
            e_phoff: U64::new(E, HEADER_SIZE as u64),
            e_shoff: U64::new(E, 0),
            e_flags: U32::new(E, 0),
            e_ehsize: U16::new(E, HEADER_SIZE as u16),
            e_phentsize: U16::new(E, PHDR_SIZE as u16),
            e_phnum: U16::new(E, phnum),
            e_shentsize: U16::new(E, 0),
            e_shnum: U16::new(E, 0),
            e_shstrndx: U16::new(E, 0),
        }
    }

    fn phdr(
        kind: u32,
        offset: u64,
        vaddr: u64,
        filesz: u64,
        memsz: u64,
        align: u64,
    ) -> ProgramHeader64<E> {
        ProgramHeader64::<E> {
            p_type: U32::new(E, kind),
            p_flags: U32::new(E, elf::PF_R | elf::PF_W),
            p_offset: U64::new(E, offset),
            p_vaddr: U64::new(E, vaddr),
            p_paddr: U64::new(E, vaddr),
            p_filesz: U64::new(E, filesz),
            p_memsz: U64::new(E, memsz),
            p_align: U64::new(E, align),
        }
    }

    fn intern(strtab: &mut Vec<u8>, text: &str) -> u32 {
        let offset = strtab.len() as u32;
        strtab.extend_from_slice(text.as_bytes());
        strtab.push(0);
        offset
    }

    /// A minimal PIE with one load segment, a dynamic section naming its
    /// soname, dependencies and exported symbols, and a one-bucket SysV hash
    /// table covering the null symbol plus `symbols`.
    fn object(soname: &str, deps: &[&str], symbols: &[(&str, u64)]) -> Vec<u8> {
        object_with_fini(soname, deps, symbols, &[])
    }

    /// Like [`object`], with a `DT_FINI_ARRAY` holding `fini` (called in reverse
    /// order, as the loader does).
    fn object_with_fini(
        soname: &str,
        deps: &[&str],
        symbols: &[(&str, u64)],
        fini: &[unsafe extern "C" fn()],
    ) -> Vec<u8> {
        let mut strtab = vec![0u8];
        let soname_offset = intern(&mut strtab, soname);
        let dep_offsets: Vec<u32> = deps.iter().map(|dep| intern(&mut strtab, dep)).collect();
        let symbol_offsets: Vec<u32> = symbols
            .iter()
            .map(|(name, _)| intern(&mut strtab, name))
            .collect();

        let mut symtab = vec![0u8; SYM_SIZE];
        for ((_, value), name_offset) in symbols.iter().zip(symbol_offsets.iter()) {
            let symbol = Sym64::<E> {
                st_name: U32::new(E, *name_offset),
                st_info: (elf::STB_GLOBAL << 4) | elf::STT_FUNC,
                st_other: 0,
                st_shndx: U16::new(E, 1),
                st_value: U64::new(E, *value),
                st_size: U64::new(E, 8),
            };
            symtab.extend_from_slice(bytes_of(&symbol));
        }

        let symbol_count = symbols.len() + 1;
        let mut hash = Vec::new();
        let hash_header = HashHeader::<E> {
            bucket_count: U32::new(E, 1),
            chain_count: U32::new(E, symbol_count as u32),
        };
        hash.extend_from_slice(bytes_of(&hash_header));
        hash.extend_from_slice(bytes_of(&U32::new(
            E,
            if symbols.is_empty() { 0 } else { 1 },
        )));
        for index in 0..symbol_count {
            let next = if index == 0 || index + 1 == symbol_count {
                0
            } else {
                (index + 1) as u32
            };
            hash.extend_from_slice(bytes_of(&U32::new(E, next)));
        }

        let fini_bytes = fini.len() * size_of::<usize>();
        let dynamic_count = 7 + deps.len() + usize::from(!fini.is_empty()) * 2;
        let mut cursor = (HEADER_SIZE + 2 * PHDR_SIZE).next_multiple_of(8);
        let dynamic_offset = cursor;
        cursor += dynamic_count * DYN_SIZE;
        cursor = cursor.next_multiple_of(4);
        let hash_offset = cursor;
        cursor += hash.len();
        let strtab_offset = cursor;
        cursor += strtab.len();
        cursor = cursor.next_multiple_of(8);
        let symtab_offset = cursor;
        cursor += symtab.len();
        cursor = cursor.next_multiple_of(8);
        let fini_offset = cursor;
        cursor += fini_bytes;
        let total = cursor;

        let mut bytes = vec![0u8; total];
        put(&mut bytes, 0, bytes_of(&header(2)));
        put(
            &mut bytes,
            HEADER_SIZE,
            bytes_of(&phdr(
                elf::PT_LOAD,
                0,
                0,
                total as u64,
                total as u64,
                PAGE as u64,
            )),
        );
        put(
            &mut bytes,
            HEADER_SIZE + PHDR_SIZE,
            bytes_of(&phdr(
                elf::PT_DYNAMIC,
                dynamic_offset as u64,
                dynamic_offset as u64,
                (dynamic_count * DYN_SIZE) as u64,
                (dynamic_count * DYN_SIZE) as u64,
                8,
            )),
        );
        put(&mut bytes, hash_offset, &hash);
        put(&mut bytes, strtab_offset, &strtab);
        put(&mut bytes, symtab_offset, &symtab);
        for (index, entry) in fini.iter().enumerate() {
            put(
                &mut bytes,
                fini_offset + index * size_of::<usize>(),
                &(*entry as usize).to_ne_bytes(),
            );
        }

        let mut entries = Vec::with_capacity(dynamic_count);
        entries.push((elf::DT_HASH, hash_offset as u64));
        entries.push((elf::DT_STRTAB, strtab_offset as u64));
        entries.push((elf::DT_STRSZ, strtab.len() as u64));
        entries.push((elf::DT_SYMTAB, symtab_offset as u64));
        entries.push((elf::DT_SYMENT, SYM_SIZE as u64));
        entries.push((elf::DT_SONAME, u64::from(soname_offset)));
        for offset in dep_offsets {
            entries.push((elf::DT_NEEDED, u64::from(offset)));
        }
        if !fini.is_empty() {
            entries.push((elf::DT_FINI_ARRAY, fini_offset as u64));
            entries.push((elf::DT_FINI_ARRAYSZ, fini_bytes as u64));
        }
        entries.push((elf::DT_NULL, 0));
        assert_eq!(entries.len(), dynamic_count);
        for (index, &(tag, value)) in entries.iter().enumerate() {
            let entry = Dyn64::<E> {
                d_tag: U64::new(E, u64::from(tag)),
                d_val: U64::new(E, value),
            };
            put(
                &mut bytes,
                dynamic_offset + index * DYN_SIZE,
                bytes_of(&entry),
            );
        }
        bytes
    }

    #[test]
    fn final_dlclose_announces_rt_delete_and_consistent() {
        let _lock = LOADER_TEST_LOCK.lock().unwrap();
        let _loader = setup_loader(&[(
            "libhelper.so",
            object("libhelper.so", &[], &[("helper_only", 0x40)]),
        )]);
        let _recorder = DebugRecorder::install();
        assert!(_r_debug.lock().is_empty());
        assert!(global_scope_empty());
        assert!(unsafe { dlsym(RTLD_DEFAULT, c"helper_only".as_ptr()) }.is_null());

        let handle = open_library(c"libhelper.so", RTLD_NOW | RTLD_LOCAL);
        assert!(!handle.is_null(), "loading libhelper.so failed");
        assert!(unsafe { dlsym(RTLD_DEFAULT, c"helper_only".as_ptr()) }.is_null());
        assert!(!unsafe { dlsym(handle, c"helper_only".as_ptr()) }.is_null());
        clear_debug_events();

        assert_eq!(unsafe { dlclose(handle) }, 0);
        assert_eq!(
            debug_events(),
            vec![
                (RTLDState::RtDelete, false),
                (RTLDState::RtConsistent, true)
            ],
            "final dlclose must notify RtDelete then RtConsistent around removal"
        );
        assert!(_r_debug.lock().is_empty());
        assert!(global_scope_empty());
        assert!(unsafe { dlsym(RTLD_DEFAULT, c"helper_only".as_ptr()) }.is_null());
    }

    #[test]
    fn failed_global_load_keeps_local_dependencies_out_of_rtld_default() {
        let _lock = LOADER_TEST_LOCK.lock().unwrap();
        let _loader = setup_loader(&[
            (
                "libglobal.so",
                object("libglobal.so", &[], &[("global_only", 0x50)]),
            ),
            (
                "libhelper.so",
                object("libhelper.so", &[], &[("helper_only", 0x40)]),
            ),
            (
                "libplugin.so",
                object(
                    "libplugin.so",
                    &["libhelper.so", "libmissing.so"],
                    &[("plugin_only", 0x60)],
                ),
            ),
        ]);
        let _recorder = DebugRecorder::install();
        assert!(_r_debug.lock().is_empty());
        assert!(global_scope_empty());

        let global = open_library(c"libglobal.so", RTLD_NOW | RTLD_GLOBAL);
        let helper = open_library(c"libhelper.so", RTLD_NOW | RTLD_LOCAL);
        assert!(!global.is_null());
        assert!(!helper.is_null());
        assert!(!unsafe { dlsym(RTLD_DEFAULT, c"global_only".as_ptr()) }.is_null());
        assert!(unsafe { dlsym(RTLD_DEFAULT, c"helper_only".as_ptr()) }.is_null());
        assert!(!unsafe { dlsym(helper, c"helper_only".as_ptr()) }.is_null());

        clear_debug_events();
        let plugin = open_library(c"libplugin.so", RTLD_NOW | RTLD_GLOBAL);
        assert!(
            plugin.is_null(),
            "the plugin's missing dependency must fail the load"
        );
        assert_eq!(
            debug_events(),
            vec![(RTLDState::RtAdd, false), (RTLDState::RtConsistent, false)],
            "failed-load cleanup must preserve the enclosing RtAdd transaction"
        );
        assert!(
            !unsafe { dlsym(RTLD_DEFAULT, c"global_only".as_ptr()) }.is_null(),
            "a dependency that was already global must stay visible"
        );
        assert!(
            unsafe { dlsym(RTLD_DEFAULT, c"helper_only".as_ptr()) }.is_null(),
            "a failed global load must not leave a local dependency visible through RTLD_DEFAULT"
        );
        assert!(unsafe { dlsym(RTLD_DEFAULT, c"plugin_only".as_ptr()) }.is_null());
        assert!(
            !unsafe { dlsym(helper, c"helper_only".as_ptr()) }.is_null(),
            "the still-open local handle must keep resolving its symbols"
        );
        assert!(!_r_debug.lock().is_empty());
        assert!(!global_scope_empty());

        assert_eq!(unsafe { dlclose(helper) }, 0);
        assert_eq!(unsafe { dlclose(global) }, 0);
        assert!(_r_debug.lock().is_empty());
        assert!(global_scope_empty());
    }

    #[test]
    fn concurrent_load_cannot_interleave_between_unload_notifications() {
        let _lock = LOADER_TEST_LOCK.lock().unwrap();
        let _loader = setup_loader(&[(
            "libhelper.so",
            object("libhelper.so", &[], &[("helper_only", 0x40)]),
        )]);
        let handle = open_library(c"libhelper.so", RTLD_NOW | RTLD_LOCAL);
        assert!(!handle.is_null());
        let _recorder = DebugRecorder::install_interleaving();

        assert_eq!(unsafe { dlclose(handle) }, 0);
        assert_eq!(
            debug_events(),
            vec![(RTLDState::RtDelete, false), (RTLDState::RtAdd, false)],
            "the unload must not report RtConsistent over a concurrent load's RtAdd"
        );
        assert!(
            _r_debug.lock().is_empty(),
            "the unloaded entry must be removed"
        );
        assert_eq!(
            _r_debug.lock().state,
            RTLDState::RtAdd,
            "the concurrent load transaction must remain open"
        );

        // Finish the simulated load: its guard reports the final consistent state.
        _r_debug.lock().state = RTLDState::RtConsistent;
    }

    #[test]
    fn deferred_dlclose_still_announces_rt_delete_and_consistent() {
        let _lock = LOADER_TEST_LOCK.lock().unwrap();
        let _loader = setup_loader(&[(
            "libhelper.so",
            object("libhelper.so", &[], &[("helper_only", 0x40)]),
        )]);
        let _recorder = DebugRecorder::install();
        let handle = open_library(c"libhelper.so", RTLD_NOW | RTLD_LOCAL);
        assert!(!handle.is_null());
        clear_debug_events();

        let snapshot = _loader.linker.lock().begin_phdr_iter();
        assert_eq!(unsafe { dlclose(handle) }, 0);
        assert_eq!(
            debug_events(),
            Vec::new(),
            "deferred unload announced early"
        );
        drop(snapshot);
        let to_drop = _loader.linker.lock().end_phdr_iter();
        assert!(!to_drop.is_empty());
        assert!(
            debug_events().is_empty(),
            "the rendezvous must wait for the finalizers"
        );
        let remaining = complete_unload_batch(_loader.linker, to_drop);
        assert!(remaining.is_empty());
        assert_eq!(
            debug_events(),
            vec![
                (RTLDState::RtDelete, false),
                (RTLDState::RtConsistent, true)
            ]
        );
        assert!(_r_debug.lock().is_empty());
        assert!(global_scope_empty());
    }

    #[test]
    fn final_dlclose_does_not_form_a_second_mut_tcb() {
        let _lock = LOADER_TEST_LOCK.lock().unwrap();
        let _loader = setup_loader(&[(
            "libhelper.so",
            object("libhelper.so", &[], &[("helper_only", 0x40)]),
        )]);
        let _recorder = DebugRecorder::install();
        let handle = open_library(c"libhelper.so", RTLD_NOW | RTLD_LOCAL);
        assert!(!handle.is_null());
        clear_debug_events();
        assert!(
            unsafe { Tcb::current_ptr() }.is_some(),
            "the caller's TCB is live before dlclose"
        );

        Tcb::reset_access_counts();
        assert_eq!(unsafe { dlclose(handle) }, 0);
        assert_eq!(
            Tcb::mut_access_count(),
            0,
            "final dlclose must not form a second &mut Tcb while the caller's tcb is live"
        );
        assert!(
            Tcb::ptr_access_count() > 0,
            "dlclose must read linker_ptr through the non-mut accessor"
        );
        assert_eq!(
            debug_events(),
            vec![
                (RTLDState::RtDelete, false),
                (RTLDState::RtConsistent, true)
            ]
        );
        assert!(_r_debug.lock().is_empty());
        assert!(global_scope_empty());
        assert!(
            unsafe { Tcb::current_ptr() }.is_some(),
            "the caller's TCB is still live after the DSO drop"
        );
    }

    #[test]
    fn batched_unload_drops_all_dsos_without_relocking() {
        let _lock = LOADER_TEST_LOCK.lock().unwrap();
        let _loader = setup_loader(&[
            ("liba.so", object("liba.so", &[], &[("a_only", 0x40)])),
            ("libb.so", object("libb.so", &[], &[("b_only", 0x50)])),
        ]);
        let _recorder = DebugRecorder::install();
        let a = open_library(c"liba.so", RTLD_NOW | RTLD_LOCAL);
        let b = open_library(c"libb.so", RTLD_NOW | RTLD_LOCAL);
        assert!(!a.is_null() && !b.is_null());
        clear_debug_events();

        let snapshot = _loader.linker.lock().begin_phdr_iter();
        assert_eq!(unsafe { dlclose(a) }, 0);
        assert_eq!(unsafe { dlclose(b) }, 0);
        assert!(debug_events().is_empty(), "deferred unload announced early");
        drop(snapshot);

        super::sync::reset_lock_acquisitions();
        let to_drop = _loader.linker.lock().end_phdr_iter();
        assert_eq!(to_drop.len(), 2, "both deferred DSOs detach together");
        assert_eq!(super::sync::lock_acquisitions(), 1);
        assert!(
            debug_events().is_empty(),
            "the rendezvous must wait for the finalizers"
        );
        let events = vec![
            (RTLDState::RtDelete, false),
            (RTLDState::RtConsistent, false),
            (RTLDState::RtDelete, false),
            (RTLDState::RtConsistent, true),
        ];
        let before_complete = super::sync::lock_acquisitions();
        let remaining = complete_unload_batch(_loader.linker, to_drop);
        assert!(remaining.is_empty());
        assert_eq!(
            super::sync::lock_acquisitions(),
            before_complete + 1,
            "one loader lock acquisition must announce and unmap the whole batch"
        );
        assert_eq!(
            debug_events(),
            events,
            "rendezvous must happen while detaching under the held loader lock"
        );
        assert!(_r_debug.lock().is_empty());
        assert!(global_scope_empty());
    }
    #[test]
    fn dt_fini_runs_before_link_map_detach_and_unmap() {
        let _lock = LOADER_TEST_LOCK.lock().unwrap();
        let _loader = setup_loader(&[(
            "libfini.so",
            object_with_fini("libfini.so", &[], &[("fini_only", 0x40)], &[fini_single]),
        )]);
        let _recorder = DebugRecorder::install();
        let handle = open_library(c"libfini.so", RTLD_NOW | RTLD_LOCAL);
        assert!(!handle.is_null(), "loading libfini.so failed");
        let base = unsafe { (*handle.cast::<DSO>()).base as usize };
        set_fini_base("libfini.so", base);
        clear_debug_events();
        clear_unload_timeline();
        assert_eq!(unsafe { dlclose(handle) }, 0);

        let timeline = unload_timeline();
        assert_eq!(
            timeline.len(),
            4,
            "expected a finalizer, two rendezvous notifications and one unmap: {timeline:?}"
        );
        let UnloadEvent::Fini {
            tag,
            base: observed_base,
            link_map_present,
            state,
            mapped,
            loader_lock_held,
            ..
        } = timeline[0]
        else {
            panic!("first unload event was not the finalizer: {timeline:?}");
        };
        assert_eq!(tag, "libfini.so");
        assert_eq!(observed_base, base);
        assert!(
            link_map_present,
            "DT_FINI must observe its link-map entry still present"
        );
        assert_eq!(
            state,
            RTLDState::RtConsistent,
            "DT_FINI must observe RtConsistent"
        );
        assert!(mapped, "DT_FINI must run before the mapping is unmapped");
        assert!(
            !loader_lock_held,
            "DT_FINI must run without the loader lock held"
        );
        assert!(
            matches!(
                timeline[1],
                UnloadEvent::Debug {
                    state: RTLDState::RtDelete,
                    empty: false
                }
            ),
            "RtDelete must follow the finalizer: {timeline:?}"
        );
        assert!(
            matches!(
                timeline[2],
                UnloadEvent::Debug {
                    state: RTLDState::RtConsistent,
                    empty: true
                }
            ),
            "RtConsistent must follow RtDelete: {timeline:?}"
        );
        assert!(
            matches!(timeline[3], UnloadEvent::Unmap { addr } if addr == base),
            "the mapping must be unmapped after the rendezvous: {timeline:?}"
        );
    }

    #[test]
    fn batched_finalizers_run_before_detach_without_between_lock() {
        let _lock = LOADER_TEST_LOCK.lock().unwrap();
        let _loader = setup_loader(&[
            (
                "liba.so",
                object_with_fini("liba.so", &[], &[("a_only", 0x40)], &[fini_a]),
            ),
            (
                "libb.so",
                object_with_fini("libb.so", &[], &[("b_only", 0x50)], &[fini_b]),
            ),
        ]);
        let _recorder = DebugRecorder::install();
        let a = open_library(c"liba.so", RTLD_NOW | RTLD_LOCAL);
        let b = open_library(c"libb.so", RTLD_NOW | RTLD_LOCAL);
        assert!(!a.is_null() && !b.is_null());
        let base_a = unsafe { (*a.cast::<DSO>()).base as usize };
        let base_b = unsafe { (*b.cast::<DSO>()).base as usize };
        set_fini_base("liba.so", base_a);
        set_fini_base("libb.so", base_b);
        clear_debug_events();

        let snapshot = _loader.linker.lock().begin_phdr_iter();
        assert_eq!(unsafe { dlclose(a) }, 0);
        assert_eq!(unsafe { dlclose(b) }, 0);
        drop(snapshot);
        clear_unload_timeline();
        let to_drop = _loader.linker.lock().end_phdr_iter();
        assert_eq!(to_drop.len(), 2, "both deferred DSOs detach together");
        let remaining = complete_unload_batch(_loader.linker, to_drop);
        assert!(remaining.is_empty());

        let timeline = unload_timeline();
        let fini: Vec<_> = timeline
            .iter()
            .filter(|event| matches!(event, UnloadEvent::Fini { .. }))
            .collect();
        assert_eq!(fini.len(), 2, "both finalizers must run: {timeline:?}");
        let mut first_acquisitions = None;
        for event in fini {
            let UnloadEvent::Fini {
                link_map_present,
                state,
                mapped,
                loader_lock_held,
                lock_acquisitions,
                ..
            } = event
            else {
                unreachable!();
            };
            assert!(
                *link_map_present,
                "a finalizer must observe its link-map entry still present"
            );
            assert_eq!(*state, RTLDState::RtConsistent);
            assert!(*mapped, "a finalizer must run before unmap");
            assert!(
                !*loader_lock_held,
                "finalizers must run outside the loader lock"
            );
            if let Some(first) = first_acquisitions {
                assert_eq!(
                    *lock_acquisitions, first,
                    "no loader lock may be acquired between destructors of a batch"
                );
            } else {
                first_acquisitions = Some(*lock_acquisitions);
            }
        }
        let last_fini = timeline
            .iter()
            .rposition(|event| matches!(event, UnloadEvent::Fini { .. }))
            .unwrap();
        let first_rendezvous = timeline
            .iter()
            .position(|event| matches!(event, UnloadEvent::Debug { .. }))
            .expect("unload must announce RtDelete");
        assert!(
            last_fini < first_rendezvous,
            "all finalizers must finish before RtDelete: {timeline:?}"
        );
        let last_rendezvous = timeline
            .iter()
            .rposition(|event| matches!(event, UnloadEvent::Debug { .. }))
            .unwrap();
        let first_unmap = timeline
            .iter()
            .position(|event| matches!(event, UnloadEvent::Unmap { .. }))
            .expect("batch unload must unmap the objects");
        assert!(
            last_rendezvous < first_unmap,
            "detach/announce must finish before unmapping: {timeline:?}"
        );
        assert!(_r_debug.lock().is_empty());
        assert!(global_scope_empty());
    }

    struct ThreadExitContext {
        linker: &'static super::sync::Mutex<Linker>,
        base_a: core::sync::atomic::AtomicUsize,
        base_b: core::sync::atomic::AtomicUsize,
    }

    /// Two deferred closes from one program-header iteration whose batch
    /// `libb.so` destructor exits the worker thread mid-batch.
    unsafe extern "C" fn thread_exit_worker(arg: *mut c_void) -> *mut c_void {
        let ctx = unsafe { Arc::from_raw(arg.cast::<ThreadExitContext>()) };
        let tcb = Box::leak(Box::new(Tcb::empty_for_test(ctx.linker as *const _)));
        Tcb::set_current(tcb);
        let a = open_library(c"liba.so", RTLD_NOW | RTLD_LOCAL);
        let b = open_library(c"libb.so", RTLD_NOW | RTLD_LOCAL);
        assert!(
            !a.is_null() && !b.is_null(),
            "worker must load both libraries"
        );
        let base_a = unsafe { (*a.cast::<DSO>()).base as usize };
        let base_b = unsafe { (*b.cast::<DSO>()).base as usize };
        ctx.base_a.store(base_a, Ordering::SeqCst);
        ctx.base_b.store(base_b, Ordering::SeqCst);
        set_fini_base("liba.so", base_a);
        set_fini_base("libb.so", base_b);
        clear_debug_events();
        clear_unload_timeline();

        let snapshot = ctx.linker.lock().begin_phdr_iter();
        assert_eq!(unsafe { dlclose(a) }, 0);
        assert_eq!(unsafe { dlclose(b) }, 0);
        drop(snapshot);
        let to_drop = ctx.linker.lock().end_phdr_iter();
        assert_eq!(to_drop.len(), 2, "both deferred closes share the batch");
        let _remaining = complete_unload_batch(ctx.linker, to_drop);
        ptr::null_mut()
    }

    /// A destructor that calls `pthread_exit` must not strand the detached
    /// batch: the finalized objects are detached from `_r_debug`, unmapped,
    /// and the pending-drop bookkeeping is balanced when the thread exits.
    #[test]
    fn thread_exit_in_batch_destructor_releases_finalized_libraries() {
        let _lock = LOADER_TEST_LOCK.lock().unwrap();
        let _loader = setup_loader(&[
            (
                "liba.so",
                object_with_fini("liba.so", &[], &[("a_only", 0x40)], &[fini_a]),
            ),
            (
                "libb.so",
                object_with_fini("libb.so", &[], &[("b_only", 0x50)], &[fini_b_exit]),
            ),
        ]);
        let _recorder = DebugRecorder::install();
        assert!(_r_debug.lock().is_empty());
        assert!(global_scope_empty());

        let ctx = Arc::new(ThreadExitContext {
            linker: _loader.linker,
            base_a: core::sync::atomic::AtomicUsize::new(0),
            base_b: core::sync::atomic::AtomicUsize::new(0),
        });
        let arg = Arc::into_raw(Arc::clone(&ctx)).cast_mut().cast::<c_void>();
        let mut thread = 0usize;
        let created = unsafe { pthread_create(&mut thread, ptr::null(), thread_exit_worker, arg) };
        assert_eq!(created, 0, "pthread_create failed");
        let joined = unsafe { pthread_join(thread, ptr::null_mut()) };
        assert_eq!(joined, 0, "pthread_join failed");

        let base_a = ctx.base_a.load(Ordering::SeqCst);
        let base_b = ctx.base_b.load(Ordering::SeqCst);
        assert_ne!(base_a, 0, "worker loaded liba.so");
        assert_ne!(base_b, 0, "worker loaded libb.so");
        assert!(
            !_r_debug.lock().contains(base_a),
            "finalized liba.so is still listed with the debugger after thread exit"
        );
        assert!(
            !_r_debug.lock().contains(base_b),
            "libb.so is still listed with the debugger after thread exit"
        );
        assert!(
            _r_debug.lock().is_empty(),
            "thread exit left debugger entries"
        );
        assert!(
            with_fs(|fs| !fs.is_mapped(base_a)).unwrap_or(false),
            "finalized liba.so is still mapped after thread exit"
        );
        assert!(
            with_fs(|fs| !fs.is_mapped(base_b)).unwrap_or(false),
            "libb.so is still mapped after thread exit"
        );
        assert!(global_scope_empty());
        assert_eq!(
            _loader.linker.lock().pending_drop_depth(),
            0,
            "thread exit did not balance the pending-drop bookkeeping"
        );

        let timeline = unload_timeline();
        let fini: Vec<_> = timeline
            .iter()
            .filter(|event| matches!(event, UnloadEvent::Fini { .. }))
            .collect();
        assert_eq!(fini.len(), 2, "both finalizers must run: {timeline:?}");
        for event in &fini {
            let UnloadEvent::Fini {
                link_map_present,
                state,
                mapped,
                loader_lock_held,
                ..
            } = event
            else {
                unreachable!();
            };
            assert!(
                *link_map_present,
                "a finalizer must observe its link-map entry still present"
            );
            assert_eq!(*state, RTLDState::RtConsistent);
            assert!(*mapped, "a finalizer must run before unmap");
            assert!(
                !*loader_lock_held,
                "finalizers must run outside the loader lock"
            );
        }
        let last_fini = timeline
            .iter()
            .rposition(|event| matches!(event, UnloadEvent::Fini { .. }))
            .unwrap();
        let first_rendezvous = timeline
            .iter()
            .position(|event| matches!(event, UnloadEvent::Debug { .. }))
            .expect("unload must announce RtDelete");
        assert!(
            last_fini < first_rendezvous,
            "finalizers must finish before detach announces unload: {timeline:?}"
        );
        let last_rendezvous = timeline
            .iter()
            .rposition(|event| matches!(event, UnloadEvent::Debug { .. }))
            .unwrap();
        let first_unmap = timeline
            .iter()
            .position(|event| matches!(event, UnloadEvent::Unmap { .. }))
            .expect("batch unload must unmap the objects");
        assert!(
            last_rendezvous < first_unmap,
            "detach/announce must finish before unmapping: {timeline:?}"
        );
        assert_eq!(
            debug_events(),
            vec![
                (RTLDState::RtDelete, false),
                (RTLDState::RtConsistent, false),
                (RTLDState::RtDelete, false),
                (RTLDState::RtConsistent, true),
            ],
            "thread exit must announce RtDelete/RtConsistent while detaching"
        );
    }

    struct KeyThreadExitContext {
        linker: &'static super::sync::Mutex<Linker>,
        base: core::sync::atomic::AtomicUsize,
    }

    /// Loads a plugin from a worker thread and `dlclose`s it. Its finalizer sets
    /// a pthread key value whose destructor is in the plugin and then calls
    /// `pthread_exit`, so this `dlclose` never returns.
    unsafe extern "C" fn key_thread_exit_worker(arg: *mut c_void) -> *mut c_void {
        let ctx = unsafe { Arc::from_raw(arg.cast::<KeyThreadExitContext>()) };
        let tcb = Box::leak(Box::new(Tcb::empty_for_test(ctx.linker as *const _)));
        Tcb::set_current(tcb);
        let handle = open_library(c"libplugin.so", RTLD_NOW | RTLD_LOCAL);
        assert!(!handle.is_null(), "worker must load libplugin.so");
        let base = unsafe { (*handle.cast::<DSO>()).base as usize };
        ctx.base.store(base, Ordering::SeqCst);
        KEY_PLUGIN_BASE.store(base, Ordering::SeqCst);
        set_fini_base("libplugin.so", base);
        clear_debug_events();
        clear_unload_timeline();
        let _ = unsafe { dlclose(handle) };
        ptr::null_mut()
    }

    /// A `dlclose` finalizer that sets a non-null pthread key value with a
    /// destructor implemented in the library, then calls `pthread_exit`, must
    /// not unmap the library before the pthread key destructor passes run. The
    /// destructor must still observe its library mapped and registered in
    /// `_r_debug`; only after it returns may the batch be detached and unmapped.
    #[test]
    fn thread_exit_key_destructor_runs_before_unloading_library() {
        let _lock = LOADER_TEST_LOCK.lock().unwrap();
        let _loader = setup_loader(&[(
            "libplugin.so",
            object_with_fini(
                "libplugin.so",
                &[],
                &[("plugin_only", 0x40)],
                &[fini_plugin_set_key_and_exit],
            ),
        )]);
        let _recorder = DebugRecorder::install();
        assert!(_r_debug.lock().is_empty());
        assert!(global_scope_empty());

        let mut key = 0usize;
        let created = unsafe {
            super::header::pthread::tls::pthread_key_create(
                &mut key,
                Some(key_destructor_in_plugin),
            )
        };
        assert_eq!(created, 0, "pthread_key_create failed");
        KEY_PLUGIN_KEY.store(key, Ordering::SeqCst);
        KEY_SENTINEL.store(0x5A5A_1234, Ordering::SeqCst);
        KEY_PLUGIN_BASE.store(0, Ordering::SeqCst);

        let ctx = Arc::new(KeyThreadExitContext {
            linker: _loader.linker,
            base: core::sync::atomic::AtomicUsize::new(0),
        });
        let arg = Arc::into_raw(Arc::clone(&ctx)).cast_mut().cast::<c_void>();
        let mut thread = 0usize;
        let created =
            unsafe { pthread_create(&mut thread, ptr::null(), key_thread_exit_worker, arg) };
        assert_eq!(created, 0, "pthread_create failed");
        let joined = unsafe { pthread_join(thread, ptr::null_mut()) };
        assert_eq!(joined, 0, "pthread_join failed");

        assert_eq!(
            unsafe { super::header::pthread::tls::pthread_key_delete(key) },
            0,
            "pthread_key_delete failed"
        );
        KEY_PLUGIN_KEY.store(usize::MAX, Ordering::SeqCst);

        let base = ctx.base.load(Ordering::SeqCst);
        assert_ne!(base, 0, "worker loaded libplugin.so");
        let timeline = unload_timeline();
        let (key_base, key_value, key_mapped, key_link_map_present) = timeline
            .iter()
            .find_map(|event| match *event {
                UnloadEvent::KeyDtor {
                    base,
                    value,
                    mapped,
                    link_map_present,
                } => Some((base, value, mapped, link_map_present)),
                _ => None,
            })
            .unwrap_or_else(|| panic!("pthread key destructor did not run: {timeline:?}"));
        assert_eq!(key_base, base);
        assert_eq!(
            key_value, 0x5A5A_1234,
            "the destructor must receive the value the finalizer set"
        );
        assert!(
            key_mapped,
            "pthread key destructor ran after its library was unmapped: {timeline:?}"
        );
        assert!(
            key_link_map_present,
            "pthread key destructor ran after its link-map entry was removed: {timeline:?}"
        );
        let key_dtor_index = timeline
            .iter()
            .position(|event| matches!(event, UnloadEvent::KeyDtor { .. }))
            .unwrap();
        let first_rendezvous = timeline
            .iter()
            .position(|event| matches!(event, UnloadEvent::Debug { .. }))
            .expect("unload must announce RtDelete");
        assert!(
            key_dtor_index < first_rendezvous,
            "the key destructor must run before `_r_debug` detach: {timeline:?}"
        );
        assert!(
            matches!(timeline.last(), Some(UnloadEvent::Unmap { addr }) if *addr == base),
            "the deferred library must be unmapped after the key destructor: {timeline:?}"
        );
        assert!(
            !_r_debug.lock().contains(base),
            "libplugin.so is still listed with the debugger after thread exit"
        );
        assert!(_r_debug.lock().is_empty());
        assert!(
            with_fs(|fs| !fs.is_mapped(base)).unwrap_or(false),
            "libplugin.so is still mapped after thread exit"
        );
        assert!(global_scope_empty());
        assert_eq!(
            _loader.linker.lock().pending_drop_depth(),
            0,
            "thread exit did not balance the pending-drop bookkeeping"
        );
    }

    struct KeyClosePluginContext {
        linker: &'static super::sync::Mutex<Linker>,
        plugin_base: core::sync::atomic::AtomicUsize,
        helper_base: core::sync::atomic::AtomicUsize,
    }

    /// Loads plugin.so (whose only dependency is helper.so), stores the only
    /// handle to it as a pthread key value, and exits the thread. The key
    /// destructor closes that handle while the thread is exiting.
    unsafe extern "C" fn key_close_plugin_worker(arg: *mut c_void) -> *mut c_void {
        let ctx = unsafe { Arc::from_raw(arg.cast::<KeyClosePluginContext>()) };
        let tcb = Box::leak(Box::new(Tcb::empty_for_test(ctx.linker as *const _)));
        Tcb::set_current(tcb);
        let handle = open_library(c"libplugin.so", RTLD_NOW | RTLD_LOCAL);
        assert!(!handle.is_null(), "worker must load libplugin.so");
        let plugin_base = unsafe { (*handle.cast::<DSO>()).base as usize };
        let helper_symbol = unsafe { dlsym(handle, c"helper_only".as_ptr()) };
        assert!(
            !helper_symbol.is_null(),
            "plugin scope must resolve the helper's symbol"
        );
        let helper_base = helper_symbol as usize - 0x40;
        ctx.plugin_base.store(plugin_base, Ordering::SeqCst);
        ctx.helper_base.store(helper_base, Ordering::SeqCst);
        set_fini_base("libplugin.so", plugin_base);
        set_fini_base("libhelper.so", helper_base);
        KEY_PLUGIN_BASE.store(plugin_base, Ordering::SeqCst);

        let key = KEY_CLOSE_PLUGIN_KEY.load(Ordering::SeqCst);
        let result =
            unsafe { super::header::pthread::tls::pthread_setspecific(key, handle.cast_const()) };
        assert_eq!(
            result, 0,
            "pthread_setspecific failed for the plugin handle"
        );
        clear_debug_events();
        clear_unload_timeline();
        unsafe { exit_thread_without_unwinding() }
    }

    /// A worker's pthread key destructor closes its only handle to plugin.so,
    /// which is the only library using helper.so. The plugin finalizer returns
    /// normally, so the dependency released when the plugin is unloaded must
    /// still run its finalizer, outside the loader lock and before its link-map
    /// entry is removed and its mapping is unmapped.
    #[test]
    fn thread_exit_key_destructor_closing_plugin_runs_dependency_finalizer() {
        let _lock = LOADER_TEST_LOCK.lock().unwrap();
        let _loader = setup_loader(&[
            (
                "libhelper.so",
                object_with_fini(
                    "libhelper.so",
                    &[],
                    &[("helper_only", 0x40)],
                    &[fini_helper],
                ),
            ),
            (
                "libplugin.so",
                object_with_fini(
                    "libplugin.so",
                    &["libhelper.so"],
                    &[("plugin_only", 0x60)],
                    &[fini_plugin],
                ),
            ),
        ]);
        let _recorder = DebugRecorder::install();
        assert!(_r_debug.lock().is_empty());
        assert!(global_scope_empty());

        let mut key = 0usize;
        let created = unsafe {
            super::header::pthread::tls::pthread_key_create(
                &mut key,
                Some(key_destructor_closes_plugin),
            )
        };
        assert_eq!(created, 0, "pthread_key_create failed");
        KEY_CLOSE_PLUGIN_KEY.store(key, Ordering::SeqCst);
        DEFERRED_QUEUE_CAPACITY_AFTER_RELEASE.store(usize::MAX, Ordering::SeqCst);

        let ctx = Arc::new(KeyClosePluginContext {
            linker: _loader.linker,
            plugin_base: core::sync::atomic::AtomicUsize::new(0),
            helper_base: core::sync::atomic::AtomicUsize::new(0),
        });
        let arg = Arc::into_raw(Arc::clone(&ctx)).cast_mut().cast::<c_void>();
        let mut thread = 0usize;
        let created =
            unsafe { pthread_create(&mut thread, ptr::null(), key_close_plugin_worker, arg) };
        assert_eq!(created, 0, "pthread_create failed");
        let joined = unsafe { pthread_join(thread, ptr::null_mut()) };
        assert_eq!(joined, 0, "pthread_join failed");

        assert_eq!(
            unsafe { super::header::pthread::tls::pthread_key_delete(key) },
            0,
            "pthread_key_delete failed"
        );
        KEY_CLOSE_PLUGIN_KEY.store(usize::MAX, Ordering::SeqCst);

        let plugin_base = ctx.plugin_base.load(Ordering::SeqCst);
        let helper_base = ctx.helper_base.load(Ordering::SeqCst);
        assert_ne!(plugin_base, 0, "worker loaded libplugin.so");
        assert_ne!(helper_base, 0, "worker loaded its helper dependency");

        let timeline = unload_timeline();
        let key_dtor = timeline
            .iter()
            .find_map(|event| match *event {
                UnloadEvent::KeyDtor {
                    base,
                    mapped,
                    link_map_present,
                    ..
                } => Some((base, mapped, link_map_present)),
                _ => None,
            })
            .unwrap_or_else(|| panic!("pthread key destructor did not run: {timeline:?}"));
        assert_eq!(key_dtor.0, plugin_base);
        assert!(
            key_dtor.1,
            "key destructor ran after the plugin was unmapped: {timeline:?}"
        );
        assert!(
            key_dtor.2,
            "key destructor ran after the plugin link-map entry was removed: {timeline:?}"
        );

        let helper_fini = timeline
            .iter()
            .find_map(|event| match *event {
                UnloadEvent::Fini {
                    tag,
                    base,
                    link_map_present,
                    state,
                    mapped,
                    loader_lock_held,
                    ..
                } if tag == "libhelper.so" && base == helper_base => {
                    Some((link_map_present, state, mapped, loader_lock_held))
                }
                _ => None,
            })
            .unwrap_or_else(|| panic!("helper dependency finalizer did not run: {timeline:?}"));
        assert!(
            helper_fini.0,
            "dependency finalizer must observe its link-map entry: {timeline:?}"
        );
        assert_eq!(helper_fini.1, RTLDState::RtConsistent);
        assert!(
            helper_fini.2,
            "dependency finalizer must run before its mapping is unmapped: {timeline:?}"
        );
        assert!(
            !helper_fini.3,
            "dependency finalizer must run outside the loader lock: {timeline:?}"
        );

        let helper_fini_index = timeline
            .iter()
            .position(|event| {
                matches!(
                    *event,
                    UnloadEvent::Fini { tag, base, .. }
                        if tag == "libhelper.so" && base == helper_base
                )
            })
            .unwrap();
        let helper_rendezvous: Vec<usize> = timeline
            .iter()
            .enumerate()
            .skip(helper_fini_index)
            .filter_map(|(index, event)| {
                matches!(event, UnloadEvent::Debug { .. }).then_some(index)
            })
            .collect();
        assert_eq!(
            helper_rendezvous.len(),
            2,
            "helper detach must announce RtDelete and RtConsistent after its finalizer: {timeline:?}"
        );
        let helper_unmap_index = timeline
            .iter()
            .position(|event| matches!(*event, UnloadEvent::Unmap { addr } if addr == helper_base))
            .unwrap_or_else(|| panic!("helper mapping was never unmapped: {timeline:?}"));
        assert!(
            helper_rendezvous[1] < helper_unmap_index,
            "helper detach announce must finish before unmap: {timeline:?}"
        );

        assert!(!_r_debug.lock().contains(plugin_base));
        assert!(!_r_debug.lock().contains(helper_base));
        assert!(_r_debug.lock().is_empty());
        assert!(
            with_fs(|fs| !fs.is_mapped(plugin_base)).unwrap_or(false),
            "libplugin.so is still mapped after thread exit"
        );
        assert!(
            with_fs(|fs| !fs.is_mapped(helper_base)).unwrap_or(false),
            "libhelper.so is still mapped after thread exit"
        );
        assert!(global_scope_empty());
        assert_eq!(
            _loader.linker.lock().pending_drop_depth(),
            0,
            "thread exit did not balance the pending-drop bookkeeping"
        );
        assert_eq!(
            DEFERRED_QUEUE_CAPACITY_AFTER_RELEASE.load(Ordering::SeqCst),
            0,
            "the deferred unload queue retained heap capacity after release"
        );
    }

    struct MultiBatchExitContext {
        linker: &'static super::sync::Mutex<Linker>,
        plugin_base: core::sync::atomic::AtomicUsize,
        helper_base: core::sync::atomic::AtomicUsize,
        second_base: core::sync::atomic::AtomicUsize,
    }

    /// Loads a plugin with a dependency and an independent second library, hands
    /// both handles to a pthread key destructor, and exits the thread. The key
    /// destructor defers both unload batches; the first batch's dependency
    /// finalizer then calls `pthread_exit`.
    unsafe extern "C" fn multi_batch_exit_worker(arg: *mut c_void) -> *mut c_void {
        let ctx = unsafe { Arc::from_raw(arg.cast::<MultiBatchExitContext>()) };
        let tcb = Box::leak(Box::new(Tcb::empty_for_test(ctx.linker as *const _)));
        Tcb::set_current(tcb);
        let plugin = open_library(c"libplugin.so", RTLD_NOW | RTLD_LOCAL);
        let second = open_library(c"libsecond.so", RTLD_NOW | RTLD_LOCAL);
        assert!(
            !plugin.is_null() && !second.is_null(),
            "worker must load both libraries"
        );
        let plugin_base = unsafe { (*plugin.cast::<DSO>()).base as usize };
        let second_base = unsafe { (*second.cast::<DSO>()).base as usize };
        let helper_symbol = unsafe { dlsym(plugin, c"helper_only".as_ptr()) };
        assert!(
            !helper_symbol.is_null(),
            "plugin scope must resolve the helper's symbol"
        );
        let helper_base = helper_symbol as usize - 0x40;
        ctx.plugin_base.store(plugin_base, Ordering::SeqCst);
        ctx.helper_base.store(helper_base, Ordering::SeqCst);
        ctx.second_base.store(second_base, Ordering::SeqCst);
        set_fini_base("libplugin.so", plugin_base);
        set_fini_base("libhelper.so", helper_base);
        set_fini_base("libsecond.so", second_base);
        KEY_CLOSE_TWO_PLUGIN.store(plugin as usize, Ordering::SeqCst);
        KEY_CLOSE_TWO_SECOND.store(second as usize, Ordering::SeqCst);
        let key = KEY_CLOSE_TWO_KEY.load(Ordering::SeqCst);
        assert_ne!(key, usize::MAX, "the test must create a pthread key");
        let sentinel = KEY_SENTINEL.load(Ordering::SeqCst) as *const c_void;
        let result = unsafe { super::header::pthread::tls::pthread_setspecific(key, sentinel) };
        assert_eq!(result, 0, "pthread_setspecific failed for the key");
        clear_debug_events();
        clear_unload_timeline();
        unsafe { exit_thread_without_unwinding() }
    }

    /// Two independent unload batches are queued while the worker exits. The
    /// first batch's dependency finalizer calls `pthread_exit`, so the release
    /// must still process the second batch instead of stranding it on the
    /// abandoned release stack.
    #[test]
    fn thread_exit_in_deferred_dependency_finalizer_releases_later_batches() {
        let _lock = LOADER_TEST_LOCK.lock().unwrap();
        let _loader = setup_loader(&[
            (
                "libhelper.so",
                object_with_fini(
                    "libhelper.so",
                    &[],
                    &[("helper_only", 0x40)],
                    &[fini_helper_exit],
                ),
            ),
            (
                "libplugin.so",
                object_with_fini(
                    "libplugin.so",
                    &["libhelper.so"],
                    &[("plugin_only", 0x60)],
                    &[fini_plugin],
                ),
            ),
            (
                "libsecond.so",
                object_with_fini(
                    "libsecond.so",
                    &[],
                    &[("second_only", 0x70)],
                    &[fini_second],
                ),
            ),
        ]);
        let _recorder = DebugRecorder::install();
        assert!(_r_debug.lock().is_empty());
        assert!(global_scope_empty());

        let mut key = 0usize;
        let created = unsafe {
            super::header::pthread::tls::pthread_key_create(
                &mut key,
                Some(key_destructor_closes_two_plugins),
            )
        };
        assert_eq!(created, 0, "pthread_key_create failed");
        KEY_CLOSE_TWO_KEY.store(key, Ordering::SeqCst);
        KEY_SENTINEL.store(0x5A5A_5678, Ordering::SeqCst);
        KEY_CLOSE_TWO_PLUGIN.store(0, Ordering::SeqCst);
        KEY_CLOSE_TWO_SECOND.store(0, Ordering::SeqCst);

        let ctx = Arc::new(MultiBatchExitContext {
            linker: _loader.linker,
            plugin_base: core::sync::atomic::AtomicUsize::new(0),
            helper_base: core::sync::atomic::AtomicUsize::new(0),
            second_base: core::sync::atomic::AtomicUsize::new(0),
        });
        let arg = Arc::into_raw(Arc::clone(&ctx)).cast_mut().cast::<c_void>();
        let mut thread = 0usize;
        let created =
            unsafe { pthread_create(&mut thread, ptr::null(), multi_batch_exit_worker, arg) };
        assert_eq!(created, 0, "pthread_create failed");
        let joined = unsafe { pthread_join(thread, ptr::null_mut()) };
        assert_eq!(joined, 0, "pthread_join failed");

        assert_eq!(
            unsafe { super::header::pthread::tls::pthread_key_delete(key) },
            0,
            "pthread_key_delete failed"
        );
        KEY_CLOSE_TWO_KEY.store(usize::MAX, Ordering::SeqCst);

        let plugin_base = ctx.plugin_base.load(Ordering::SeqCst);
        let helper_base = ctx.helper_base.load(Ordering::SeqCst);
        let second_base = ctx.second_base.load(Ordering::SeqCst);
        assert_ne!(plugin_base, 0, "worker loaded libplugin.so");
        assert_ne!(helper_base, 0, "worker loaded its helper dependency");
        assert_ne!(second_base, 0, "worker loaded libsecond.so");

        let timeline = unload_timeline();
        let helper_fini = timeline.iter().any(|event| {
            matches!(
                *event,
                UnloadEvent::Fini { tag, base, .. }
                    if tag == "libhelper.so" && base == helper_base
            )
        });
        assert!(
            helper_fini,
            "the dependency finalizer must run during deferred release: {timeline:?}"
        );
        for (name, base) in [
            ("libplugin.so", plugin_base),
            ("libhelper.so", helper_base),
            ("libsecond.so", second_base),
        ] {
            assert!(
                !_r_debug.lock().contains(base),
                "{name} is still listed with the debugger after thread exit"
            );
            assert!(
                with_fs(|fs| !fs.is_mapped(base)).unwrap_or(false),
                "{name} is still mapped after thread exit"
            );
        }
        assert!(
            _r_debug.lock().is_empty(),
            "thread exit left debugger entries"
        );
        assert!(global_scope_empty());
        assert_eq!(
            _loader.linker.lock().pending_drop_depth(),
            0,
            "thread exit did not balance the pending-drop bookkeeping"
        );
    }

    extern "C" fn count_cleanup_runs(arg: *mut c_void) {
        let counter = unsafe { &*arg.cast::<core::sync::atomic::AtomicUsize>() };
        counter.fetch_add(1, Ordering::SeqCst);
    }

    struct RecursiveCleanupExitContext {
        linker: &'static super::sync::Mutex<Linker>,
        cleanup_runs: core::sync::atomic::AtomicUsize,
        plugin_base: core::sync::atomic::AtomicUsize,
        helper_base: core::sync::atomic::AtomicUsize,
    }

    /// Pushes a pthread cleanup handler, registers a pthread key destructor
    /// that closes `libplugin.so` (whose dependency `libhelper.so` calls
    /// `pthread_exit` from its finalizer), and exits the thread.
    unsafe extern "C" fn recursive_cleanup_exit_worker(arg: *mut c_void) -> *mut c_void {
        let ctx = unsafe { Arc::from_raw(arg.cast::<RecursiveCleanupExitContext>()) };
        let tcb = Box::leak(Box::new(Tcb::empty_for_test(ctx.linker as *const _)));
        Tcb::set_current(tcb);
        let plugin = open_library(c"libplugin.so", RTLD_NOW | RTLD_LOCAL);
        assert!(!plugin.is_null(), "worker must load libplugin.so");
        let plugin_base = unsafe { (*plugin.cast::<DSO>()).base as usize };
        let helper_symbol = unsafe { dlsym(plugin, c"helper_only".as_ptr()) };
        assert!(
            !helper_symbol.is_null(),
            "plugin scope must resolve the helper's symbol"
        );
        let helper_base = helper_symbol as usize - 0x40;
        ctx.plugin_base.store(plugin_base, Ordering::SeqCst);
        ctx.helper_base.store(helper_base, Ordering::SeqCst);
        set_fini_base("libplugin.so", plugin_base);
        set_fini_base("libhelper.so", helper_base);
        KEY_PLUGIN_BASE.store(plugin_base, Ordering::SeqCst);

        let key = KEY_CLOSE_PLUGIN_KEY.load(Ordering::SeqCst);
        let result =
            unsafe { super::header::pthread::tls::pthread_setspecific(key, plugin.cast_const()) };
        assert_eq!(result, 0, "pthread_setspecific failed for plugin handle");

        let mut cleanup_entry = super::header::pthread::CleanupLinkedListEntry::new(
            count_cleanup_runs,
            core::ptr::from_ref(&ctx.cleanup_runs)
                .cast_mut()
                .cast::<c_void>(),
        );
        unsafe {
            super::header::pthread::__relibc_internal_pthread_cleanup_push(
                (&raw mut cleanup_entry).cast::<c_void>(),
            );
        }

        clear_debug_events();
        clear_unload_timeline();
        unsafe { exit_thread_without_unwinding() }
    }

    /// When a thread exits with a registered `pthread_cleanup_push` handler and
    /// a deferred dependency finalizer later calls `pthread_exit`, the
    /// recursive thread-exit pass must not re-run the already-executed cleanup
    /// handler.
    #[test]
    fn recursive_pthread_exit_does_not_rerun_earlier_cleanup_handlers() {
        let _lock = LOADER_TEST_LOCK.lock().unwrap();
        let _loader = setup_loader(&[
            (
                "libhelper.so",
                object_with_fini(
                    "libhelper.so",
                    &[],
                    &[("helper_only", 0x40)],
                    &[fini_helper_exit],
                ),
            ),
            (
                "libplugin.so",
                object_with_fini(
                    "libplugin.so",
                    &["libhelper.so"],
                    &[("plugin_only", 0x60)],
                    &[fini_plugin],
                ),
            ),
        ]);
        let _recorder = DebugRecorder::install();
        assert!(_r_debug.lock().is_empty());
        assert!(global_scope_empty());

        let mut key = 0usize;
        let created = unsafe {
            super::header::pthread::tls::pthread_key_create(
                &mut key,
                Some(key_destructor_closes_plugin),
            )
        };
        assert_eq!(created, 0, "pthread_key_create failed");
        KEY_CLOSE_PLUGIN_KEY.store(key, Ordering::SeqCst);
        DEFERRED_QUEUE_CAPACITY_AFTER_RELEASE.store(usize::MAX, Ordering::SeqCst);

        let ctx = Arc::new(RecursiveCleanupExitContext {
            linker: _loader.linker,
            cleanup_runs: core::sync::atomic::AtomicUsize::new(0),
            plugin_base: core::sync::atomic::AtomicUsize::new(0),
            helper_base: core::sync::atomic::AtomicUsize::new(0),
        });
        let arg = Arc::into_raw(Arc::clone(&ctx)).cast_mut().cast::<c_void>();
        let mut thread = 0usize;
        let created =
            unsafe { pthread_create(&mut thread, ptr::null(), recursive_cleanup_exit_worker, arg) };
        assert_eq!(created, 0, "pthread_create failed");
        let joined = unsafe { pthread_join(thread, ptr::null_mut()) };
        assert_eq!(joined, 0, "pthread_join failed");

        assert_eq!(
            unsafe { super::header::pthread::tls::pthread_key_delete(key) },
            0,
            "pthread_key_delete failed"
        );
        KEY_CLOSE_PLUGIN_KEY.store(usize::MAX, Ordering::SeqCst);

        assert_eq!(
            ctx.cleanup_runs.load(Ordering::SeqCst),
            1,
            "earlier pthread cleanup handler ran more than once after recursive pthread_exit"
        );
        let plugin_base = ctx.plugin_base.load(Ordering::SeqCst);
        let helper_base = ctx.helper_base.load(Ordering::SeqCst);
        assert!(!_r_debug.lock().contains(plugin_base));
        assert!(!_r_debug.lock().contains(helper_base));
        assert!(_r_debug.lock().is_empty());
        assert!(with_fs(|fs| !fs.is_mapped(plugin_base)).unwrap_or(false));
        assert!(with_fs(|fs| !fs.is_mapped(helper_base)).unwrap_or(false));
        assert!(global_scope_empty());
        assert_eq!(_loader.linker.lock().pending_drop_depth(), 0);
        assert_eq!(
            DEFERRED_QUEUE_CAPACITY_AFTER_RELEASE.load(Ordering::SeqCst),
            0
        );
    }

    struct InterruptedDrainSync {
        linker: &'static super::sync::Mutex<Linker>,
        plugin_base: core::sync::atomic::AtomicUsize,
        shared_base: core::sync::atomic::AtomicUsize,
        worker_in_key_dtor: core::sync::atomic::AtomicBool,
        main_closed_other: core::sync::atomic::AtomicBool,
    }

    extern "C" fn key_destructor_sync_with_main(value: *mut c_void) {
        let sync = unsafe { &*value.cast::<InterruptedDrainSync>() };
        sync.worker_in_key_dtor.store(true, Ordering::SeqCst);
        while !sync.main_closed_other.load(Ordering::SeqCst) {
            std::thread::yield_now();
        }
    }

    unsafe extern "C" fn interrupted_drain_worker(arg: *mut c_void) -> *mut c_void {
        let ctx = unsafe { Arc::from_raw(arg.cast::<InterruptedDrainSync>()) };
        let tcb = Box::leak(Box::new(Tcb::empty_for_test(ctx.linker as *const _)));
        Tcb::set_current(tcb);
        let plugin = open_library(c"libplugin.so", RTLD_NOW | RTLD_LOCAL);
        assert!(!plugin.is_null(), "worker must load libplugin.so");
        let plugin_base = unsafe { (*plugin.cast::<DSO>()).base as usize };
        let shared_sym = unsafe { dlsym(plugin, c"shared_only".as_ptr()) };
        assert!(!shared_sym.is_null(), "plugin must resolve shared_only");
        let shared_base = shared_sym as usize - 0x40;
        ctx.plugin_base.store(plugin_base, Ordering::SeqCst);
        ctx.shared_base.store(shared_base, Ordering::SeqCst);
        set_fini_base("libplugin.so", plugin_base);
        set_fini_base("libshared.so", shared_base);

        let key = KEY_PLUGIN_KEY.load(Ordering::SeqCst);
        let sync_ptr = Arc::as_ptr(&ctx).cast::<c_void>();
        let result = unsafe { super::header::pthread::tls::pthread_setspecific(key, sync_ptr) };
        assert_eq!(result, 0, "pthread_setspecific failed");

        let _ = unsafe { dlclose(plugin) };
        ptr::null_mut()
    }

    /// When a worker's `dlclose` finalizer exits via `pthread_exit` while a
    /// peer thread normally closes another library sharing a dependency,
    /// releasing the worker's deferred batch must still run the newly
    /// unreferenced shared dependency's finalizer outside the loader lock
    /// before detaching and unmapping it.
    #[test]
    fn interrupted_thread_exit_still_runs_drained_dependency_finalizers() {
        let _lock = LOADER_TEST_LOCK.lock().unwrap();
        let _loader = setup_loader(&[
            (
                "libshared.so",
                object_with_fini(
                    "libshared.so",
                    &[],
                    &[("shared_only", 0x40)],
                    &[fini_shared],
                ),
            ),
            (
                "libplugin.so",
                object_with_fini(
                    "libplugin.so",
                    &["libshared.so"],
                    &[("plugin_only", 0x60)],
                    &[fini_plugin_exit],
                ),
            ),
            (
                "libother.so",
                object_with_fini(
                    "libother.so",
                    &["libshared.so"],
                    &[("other_only", 0x70)],
                    &[fini_other],
                ),
            ),
        ]);
        let _recorder = DebugRecorder::install();
        assert!(_r_debug.lock().is_empty());
        assert!(global_scope_empty());

        let other = open_library(c"libother.so", RTLD_NOW | RTLD_LOCAL);
        assert!(!other.is_null(), "main thread must load libother.so");
        let other_base = unsafe { (*other.cast::<DSO>()).base as usize };
        set_fini_base("libother.so", other_base);

        let mut key = 0usize;
        let created = unsafe {
            super::header::pthread::tls::pthread_key_create(
                &mut key,
                Some(key_destructor_sync_with_main),
            )
        };
        assert_eq!(created, 0, "pthread_key_create failed");
        KEY_PLUGIN_KEY.store(key, Ordering::SeqCst);

        clear_debug_events();
        clear_unload_timeline();

        let ctx = Arc::new(InterruptedDrainSync {
            linker: _loader.linker,
            plugin_base: core::sync::atomic::AtomicUsize::new(0),
            shared_base: core::sync::atomic::AtomicUsize::new(0),
            worker_in_key_dtor: core::sync::atomic::AtomicBool::new(false),
            main_closed_other: core::sync::atomic::AtomicBool::new(false),
        });
        let arg = Arc::into_raw(Arc::clone(&ctx)).cast_mut().cast::<c_void>();
        let mut thread = 0usize;
        let created =
            unsafe { pthread_create(&mut thread, ptr::null(), interrupted_drain_worker, arg) };
        assert_eq!(created, 0, "pthread_create failed");

        while !ctx.worker_in_key_dtor.load(Ordering::SeqCst) {
            std::thread::yield_now();
        }
        assert_eq!(unsafe { dlclose(other) }, 0, "main dlclose(libother.so)");
        ctx.main_closed_other.store(true, Ordering::SeqCst);

        let joined = unsafe { pthread_join(thread, ptr::null_mut()) };
        assert_eq!(joined, 0, "pthread_join failed");

        assert_eq!(
            unsafe { super::header::pthread::tls::pthread_key_delete(key) },
            0,
            "pthread_key_delete failed"
        );
        KEY_PLUGIN_KEY.store(usize::MAX, Ordering::SeqCst);

        let plugin_base = ctx.plugin_base.load(Ordering::SeqCst);
        let shared_base = ctx.shared_base.load(Ordering::SeqCst);
        assert_ne!(plugin_base, 0);
        assert_ne!(shared_base, 0);

        let timeline = unload_timeline();
        let shared_fini = timeline
            .iter()
            .find_map(|event| match *event {
                UnloadEvent::Fini {
                    tag,
                    base,
                    link_map_present,
                    state,
                    mapped,
                    loader_lock_held,
                    ..
                } if tag == "libshared.so" && base == shared_base => {
                    Some((link_map_present, state, mapped, loader_lock_held))
                }
                _ => None,
            })
            .unwrap_or_else(|| {
                panic!(
                    "shared dependency finalizer was skipped after peer thread closed normally: {timeline:?}"
                )
            });
        assert!(
            shared_fini.0,
            "libshared.so must be in _r_debug during fini"
        );
        assert_eq!(shared_fini.1, RTLDState::RtConsistent);
        assert!(shared_fini.2, "libshared.so must stay mapped during fini");
        assert!(
            !shared_fini.3,
            "libshared.so finalizer must run outside the loader lock"
        );

        for (name, base) in [
            ("libother.so", other_base),
            ("libplugin.so", plugin_base),
            ("libshared.so", shared_base),
        ] {
            assert!(
                !_r_debug.lock().contains(base),
                "{name} is still in _r_debug"
            );
            assert!(
                with_fs(|fs| !fs.is_mapped(base)).unwrap_or(false),
                "{name} is still mapped"
            );
        }
        assert!(_r_debug.lock().is_empty());
        assert!(global_scope_empty());
        assert_eq!(_loader.linker.lock().pending_drop_depth(), 0);
    }

    struct LateKeyDtorContext {
        linker: &'static super::sync::Mutex<Linker>,
        plugin_base: core::sync::atomic::AtomicUsize,
        helper_base: core::sync::atomic::AtomicUsize,
        leaf_base: core::sync::atomic::AtomicUsize,
    }

    /// Loads `libplugin.so` -> `libhelper.so` -> `libleaf.so` and closes the
    /// plugin. The plugin finalizer exits via `pthread_exit`; `libhelper.so`'s
    /// late finalizer registers a pthread key destructor in `libhelper.so` and
    /// returns normally; `libleaf.so`'s finalizer then calls `pthread_exit`.
    unsafe extern "C" fn late_key_dtor_worker(arg: *mut c_void) -> *mut c_void {
        let ctx = unsafe { Arc::from_raw(arg.cast::<LateKeyDtorContext>()) };
        let tcb = Box::leak(Box::new(Tcb::empty_for_test(ctx.linker as *const _)));
        Tcb::set_current(tcb);
        let plugin = open_library(c"libplugin.so", RTLD_NOW | RTLD_LOCAL);
        assert!(!plugin.is_null(), "worker must load libplugin.so");
        let plugin_base = unsafe { (*plugin.cast::<DSO>()).base as usize };
        let helper_sym = unsafe { dlsym(plugin, c"helper_only".as_ptr()) };
        assert!(!helper_sym.is_null(), "plugin must resolve helper_only");
        let helper_base = helper_sym as usize - 0x40;
        let leaf_handle = open_library(
            c"libleaf.so",
            crate::dlfcn::RTLD_LAZY | RTLD_LOCAL | crate::dlfcn::RTLD_NOLOAD,
        );
        assert!(!leaf_handle.is_null(), "libleaf.so must already be loaded");
        let leaf_base = unsafe { (*leaf_handle.cast::<DSO>()).base as usize };
        assert_eq!(unsafe { dlclose(leaf_handle) }, 0);
        ctx.plugin_base.store(plugin_base, Ordering::SeqCst);
        ctx.helper_base.store(helper_base, Ordering::SeqCst);
        ctx.leaf_base.store(leaf_base, Ordering::SeqCst);
        set_fini_base("libplugin.so", plugin_base);
        set_fini_base("libhelper.so", helper_base);
        set_fini_base("libleaf.so", leaf_base);
        KEY_PLUGIN_BASE.store(helper_base, Ordering::SeqCst);
        clear_debug_events();
        clear_unload_timeline();
        let _ = unsafe { dlclose(plugin) };
        ptr::null_mut()
    }

    /// A dependency finalizer that runs during `release_deferred_exit_unloads`
    /// may register a pthread key value whose destructor lives in that
    /// dependency. That destructor must run before the dependency is detached
    /// and unmapped, and a later dependency finalizer calling `pthread_exit`
    /// must not invoke a destructor inside the already-unmapped dependency.
    #[test]
    fn late_dependency_finalizer_key_destructor_runs_before_unmap() {
        let _lock = LOADER_TEST_LOCK.lock().unwrap();
        let _loader = setup_loader(&[
            (
                "libleaf.so",
                object_with_fini("libleaf.so", &[], &[("leaf_only", 0x50)], &[fini_leaf_exit]),
            ),
            (
                "libhelper.so",
                object_with_fini(
                    "libhelper.so",
                    &["libleaf.so"],
                    &[("helper_only", 0x40)],
                    &[fini_helper_set_key],
                ),
            ),
            (
                "libplugin.so",
                object_with_fini(
                    "libplugin.so",
                    &["libhelper.so"],
                    &[("plugin_only", 0x60)],
                    &[fini_plugin_exit],
                ),
            ),
        ]);
        let _recorder = DebugRecorder::install();
        assert!(_r_debug.lock().is_empty());
        assert!(global_scope_empty());

        let mut key = 0usize;
        let created = unsafe {
            super::header::pthread::tls::pthread_key_create(
                &mut key,
                Some(key_destructor_in_plugin),
            )
        };
        assert_eq!(created, 0, "pthread_key_create failed");
        KEY_PLUGIN_KEY.store(key, Ordering::SeqCst);
        KEY_SENTINEL.store(0x5A5A_9999, Ordering::SeqCst);
        KEY_PLUGIN_BASE.store(0, Ordering::SeqCst);
        DEFERRED_QUEUE_CAPACITY_AFTER_RELEASE.store(usize::MAX, Ordering::SeqCst);

        let ctx = Arc::new(LateKeyDtorContext {
            linker: _loader.linker,
            plugin_base: core::sync::atomic::AtomicUsize::new(0),
            helper_base: core::sync::atomic::AtomicUsize::new(0),
            leaf_base: core::sync::atomic::AtomicUsize::new(0),
        });
        let arg = Arc::into_raw(Arc::clone(&ctx)).cast_mut().cast::<c_void>();
        let mut thread = 0usize;
        let created =
            unsafe { pthread_create(&mut thread, ptr::null(), late_key_dtor_worker, arg) };
        assert_eq!(created, 0, "pthread_create failed");
        let joined = unsafe { pthread_join(thread, ptr::null_mut()) };
        assert_eq!(joined, 0, "pthread_join failed");

        assert_eq!(
            unsafe { super::header::pthread::tls::pthread_key_delete(key) },
            0,
            "pthread_key_delete failed"
        );
        KEY_PLUGIN_KEY.store(usize::MAX, Ordering::SeqCst);

        let plugin_base = ctx.plugin_base.load(Ordering::SeqCst);
        let helper_base = ctx.helper_base.load(Ordering::SeqCst);
        let leaf_base = ctx.leaf_base.load(Ordering::SeqCst);
        assert_ne!(plugin_base, 0);
        assert_ne!(helper_base, 0);
        assert_ne!(leaf_base, 0);

        let timeline = unload_timeline();
        let key_dtors: Vec<_> = timeline
            .iter()
            .filter_map(|event| match *event {
                UnloadEvent::KeyDtor {
                    base,
                    value,
                    mapped,
                    link_map_present,
                } => Some((base, value, mapped, link_map_present)),
                _ => None,
            })
            .collect();
        assert_eq!(
            key_dtors.len(),
            1,
            "helper's key destructor must run exactly once: {timeline:?}"
        );
        assert_eq!(key_dtors[0].0, helper_base);
        assert_eq!(key_dtors[0].1, 0x5A5A_9999);
        assert!(
            key_dtors[0].2,
            "helper's key destructor ran after libhelper.so was unmapped: {timeline:?}"
        );
        assert!(
            key_dtors[0].3,
            "helper's key destructor ran after libhelper.so left _r_debug: {timeline:?}"
        );

        let key_dtor_idx = timeline
            .iter()
            .position(|event| matches!(event, UnloadEvent::KeyDtor { .. }))
            .unwrap();
        let helper_unmap_idx = timeline
            .iter()
            .position(|event| matches!(*event, UnloadEvent::Unmap { addr } if addr == helper_base))
            .unwrap();
        assert!(
            key_dtor_idx < helper_unmap_idx,
            "helper's key destructor must complete before libhelper.so is unmapped: {timeline:?}"
        );

        for (name, base) in [
            ("libplugin.so", plugin_base),
            ("libhelper.so", helper_base),
            ("libleaf.so", leaf_base),
        ] {
            assert!(
                !_r_debug.lock().contains(base),
                "{name} is still in _r_debug"
            );
            assert!(
                with_fs(|fs| !fs.is_mapped(base)).unwrap_or(false),
                "{name} is still mapped"
            );
        }
        assert!(_r_debug.lock().is_empty());
        assert!(global_scope_empty());
        assert_eq!(_loader.linker.lock().pending_drop_depth(), 0);
        assert_eq!(
            DEFERRED_QUEUE_CAPACITY_AFTER_RELEASE.load(Ordering::SeqCst),
            0
        );
    }
}
