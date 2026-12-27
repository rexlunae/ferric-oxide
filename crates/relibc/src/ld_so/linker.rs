use alloc::{
    borrow::Cow,
    collections::BTreeMap,
    string::{String, ToString},
    sync::{Arc, Weak},
    vec::Vec,
};
use core::cell::{Cell, RefCell};
use object::elf;
#[cfg(not(target_arch = "x86"))]
use object::{
    NativeEndian,
    read::elf::{Rela as _, Sym},
};

#[cfg(target_os = "redox")]
use core::ptr;

#[cfg(target_os = "redox")]
use crate::platform::{Pal, Sys};
use crate::{
    c_str::{CStr, CString},
    header::{
        dl_tls::{__tls_get_addr, dl_tls_index},
        fcntl,
        pthread::{
            __relibc_internal_pthread_cleanup_pop, __relibc_internal_pthread_cleanup_push,
            CleanupLinkedListEntry,
        },
        unistd::F_OK,
    },
    ld_so::dso::{Dyn, SymbolBinding},
    platform::types::c_void,
    sync::{Mutex, rwlock::RwLock},
};

#[cfg(not(target_arch = "x86"))]
use crate::{ld_so::dso::resolve_sym, platform::types::c_uint};

#[cfg(not(target_arch = "x86"))]
use super::dso::Rela;
use super::{
    access::accessible,
    debug::{_r_debug, RTLDState, notify_debugger},
    dso::{DSO, ProgramHeader},
    image,
    tcb::{Master, Tcb},
};

pub use super::load_error::{DlError, LoadError, ObjectIoOperation};
use super::mmap_file::MmapFile;

pub type Result<T> = core::result::Result<T, DlError>;

pub(super) static GLOBAL_SCOPE: RwLock<Scope> = RwLock::new(Scope::global());

#[derive(Clone, Debug)]
pub struct Symbol<'a> {
    pub name: &'a str,
    pub value: usize,
    pub base: usize,
    pub size: usize,
    pub sym_type: u8,
}

impl Symbol<'_> {
    pub fn as_ptr(&self) -> *mut c_void {
        (self.base + self.value) as *mut c_void
    }
}

#[derive(Debug, Default, Copy, Clone, PartialEq)]
pub enum Resolve {
    /// Resolve all undefined symbols immediately.
    #[cfg_attr(not(target_arch = "x86_64"), default)]
    Now,
    /// Perform lazy binding (i.e. symbols will be resolved when they are first
    /// used).
    #[cfg_attr(target_arch = "x86_64", default)]
    Lazy,
}

#[derive(Debug, Copy, Clone, PartialEq)]
pub enum ScopeKind {
    Global,
    Local,
}

pub enum Scope {
    /// The global scope initially contains the main program and all of its
    /// dependencies. Additional objects will be added to this scope via
    /// `dlopen(2)` if the `RTLD_GLOBAL` flag is set.
    Global { objs: Vec<Weak<DSO>> },
    Local {
        owner: Option<Weak<DSO>>,
        objs: Vec<Arc<DSO>>,
    },
}

impl Scope {
    #[inline]
    const fn global() -> Self {
        Self::Global { objs: Vec::new() }
    }

    #[inline]
    const fn local() -> Self {
        Self::Local {
            owner: None,
            objs: Vec::new(),
        }
    }

    fn set_owner(&mut self, obj: Weak<DSO>) {
        match self {
            Self::Global { .. } => panic!("attempted to set global scope owner"),
            Self::Local { owner, .. } => {
                assert!(owner.is_none(), "attempted to change local scope owner");
                *owner = Some(obj);
            }
        }
    }

    fn add(&mut self, target: &Arc<DSO>) {
        match self {
            Self::Global { objs } => {
                let target = Arc::downgrade(target);
                for obj in objs.iter() {
                    if Weak::ptr_eq(obj, &target) {
                        return;
                    }
                }

                objs.push(target);
            }

            Self::Local { objs, .. } => {
                for obj in objs.iter() {
                    if Arc::ptr_eq(obj, target) {
                        return;
                    }
                }

                objs.push(target.clone());
            }
        }
    }

    pub(super) fn get_sym<'a>(
        &self,
        name: &'a str,
    ) -> Option<(Symbol<'a>, SymbolBinding, Arc<DSO>)> {
        self._get_sym(name, 0)
    }

    pub(super) fn _get_sym<'a>(
        &self,
        name: &'a str,
        skip: usize,
    ) -> Option<(Symbol<'a>, SymbolBinding, Arc<DSO>)> {
        let mut res = None;

        let get_sym = |obj: Arc<DSO>| {
            if let Some((sym, binding)) = obj.get_sym(name) {
                if binding.is_global() {
                    return Some((sym, binding, obj.clone()));
                }

                res = Some((sym, binding, obj.clone()));
            }

            None
        };

        match self {
            Self::Global { objs } => objs
                .iter()
                .skip(skip)
                .map(|o| o.upgrade().unwrap())
                .find_map(get_sym),
            Self::Local { owner, objs } => {
                let owner = owner
                    .as_ref()
                    .expect("local scope without owner")
                    .upgrade()
                    .expect("local scope owner was dropped");

                core::iter::once(owner)
                    .chain(objs.iter().cloned())
                    .skip(skip)
                    .find_map(get_sym)
            }
        }
        .or(res)
    }

    fn copy_into(&self, other: &mut Self) {
        match (self, other) {
            (Self::Local { owner, objs }, Self::Global { objs: other_objs }) => {
                // FIXME: may have duplicates
                let owner = owner.as_ref().expect("local scope without owner");
                other_objs.push(owner.clone());
                other_objs.extend(objs.iter().map(Arc::downgrade));
            }

            _ => unreachable!(),
        }
    }

    fn debug(&self) {
        match self {
            Self::Global { objs } => {
                println!(
                    "[@global] {:?}",
                    objs.iter()
                        .map(|x| x.upgrade().unwrap().name.clone())
                        .collect::<Vec<_>>()
                );
            }

            Self::Local { owner, objs } => {
                let owner = owner.as_ref().unwrap().upgrade().unwrap();
                println!(
                    "[{}] {:?}",
                    owner.name,
                    objs.iter().map(|x| x.name.clone()).collect::<Vec<_>>()
                )
            }
        }
    }
}

bitflags::bitflags! {
    #[derive(Debug, Default)]
    pub struct DebugFlags: u32 {
        /// Display what objects and where they are being loaded.
        const LOAD = 1 << 1;
        /// Display library search paths.
        const SEARCH = 1 << 2;
        /// Display scope information.
        const SCOPES = 1 << 3;
    }
}

#[derive(Default)]
pub struct Config {
    pub debug_flags: DebugFlags,
    library_path: Option<String>,
    /// Resolve symbols at program startup.
    bind_now: bool,
}

impl Config {
    pub fn from_env(env: &BTreeMap<String, String>) -> Self {
        let debug_flags = env
            .get("LD_DEBUG")
            .map(|value| {
                let mut flags = DebugFlags::empty();
                for opt in value.split(',') {
                    flags |= match opt {
                        "load" => DebugFlags::LOAD,
                        "search" => DebugFlags::SEARCH,
                        "scopes" => DebugFlags::SCOPES,
                        "all" => DebugFlags::all(),
                        _ => {
                            eprintln!("[ld.so]: unknown debug flag '{}'", opt);
                            DebugFlags::empty()
                        }
                    };
                }

                flags
            })
            .unwrap_or(DebugFlags::empty());

        Self {
            debug_flags,
            library_path: env.get("LD_LIBRARY_PATH").cloned(),
            bind_now: env
                .get("LD_BIND_NOW")
                .map(|value| !value.is_empty())
                .unwrap_or_default(),
        }
    }
}

pub struct Me {
    pub base: *const u8,
    pub phdrs: &'static [ProgramHeader],
    pub dyns: &'static [Dyn],
}

pub struct Linker {
    config: Config,

    me: Me,

    next_object_id: usize,
    next_tls_module_id: usize,
    tls_size: usize,
    objects: BTreeMap<usize, Arc<DSO>>,
    name_to_object_id_map: BTreeMap<String, usize>,
    phdr_iter_depth: usize,
    pending_drop_depth: usize,
    deferred_unloads: Vec<usize>,
}

const ROOT_ID: usize = 1;

/// Keeps `_r_debug` in the adding state for the duration of a load and
/// restores the consistent state on success, error, or unwinding.
struct DebugStateGuard;

impl DebugStateGuard {
    fn new() -> Self {
        _r_debug.lock().state = RTLDState::RtAdd;
        notify_debugger();
        Self
    }
}

impl Drop for DebugStateGuard {
    fn drop(&mut self) {
        _r_debug.lock().state = RTLDState::RtConsistent;
        notify_debugger();
    }
}

impl Linker {
    pub fn new(me: Me, config: Config) -> Self {
        Self {
            me,
            config,
            next_object_id: ROOT_ID,
            next_tls_module_id: 1,
            tls_size: 0,
            objects: BTreeMap::new(),
            name_to_object_id_map: BTreeMap::new(),
            phdr_iter_depth: 0,
            pending_drop_depth: 0,
            deferred_unloads: Vec::new(),
        }
    }

    pub fn load_program(&mut self, path: &str, base_addr: Option<usize>) -> Result<usize> {
        let dso = self.load_object(
            path,
            None,
            base_addr,
            false,
            if self.config.bind_now {
                Resolve::Now
            } else {
                Resolve::default()
            },
            ScopeKind::Global,
        )?;
        Ok(dso.entry_point)
    }

    /// Begins a `dl_iterate_phdr` pass, pinning a snapshot of loaded DSOs and
    /// deferring final removal of any `dlclose`d objects until
    /// [`Self::end_phdr_iter`] runs after all snapshots are dropped.
    pub fn begin_phdr_iter(&mut self) -> Vec<Arc<DSO>> {
        self.phdr_iter_depth += 1;
        self.objects.values().cloned().collect()
    }

    /// Completes a `dl_iterate_phdr` pass after the caller has dropped its
    /// snapshot `Vec<Arc<DSO>>`, detaching any deferred `dlclose` unloads once
    /// no active iteration snapshots remain.
    ///
    /// Returns detached `Arc<DSO>` handles for the caller to pass to
    /// [`complete_unload_batch`] **after** releasing the linker mutex. That
    /// function runs the objects' finalizers outside the mutex so they can
    /// safely call `dlsym`/`dlopen`/`dlclose`, then announces and unmaps the
    /// whole batch under the loader lock. Continue while the returned `Vec` is
    /// non-empty so dependencies previously retained by the dropped objects'
    /// local scopes are also unloaded.
    #[must_use]
    pub fn end_phdr_iter(&mut self) -> Vec<Arc<DSO>> {
        self.phdr_iter_depth = self.phdr_iter_depth.saturating_sub(1);
        self.drain_deferred_unloads()
    }

    /// Marks the caller's previous non-empty detached batch as freed, then
    /// drains any newly eligible deferred unloads. Called by
    /// [`complete_unload_batch`] while it holds the loader lock.
    #[must_use]
    pub fn finish_drop_and_drain(&mut self) -> Vec<Arc<DSO>> {
        self.pending_drop_depth = self.pending_drop_depth.saturating_sub(1);
        self.drain_deferred_unloads()
    }

    /// Number of detached batches awaiting [`Self::finish_drop_and_drain`],
    /// for host tests that check a thread exit inside a batch finalizer
    /// restores the bookkeeping.
    #[cfg(test)]
    pub fn pending_drop_depth(&self) -> usize {
        self.pending_drop_depth
    }

    /// Drains any pending deferred unloads whose reference count has reached 1
    /// (held only by `self.objects`), detaching them to be dropped outside the
    /// linker mutex.
    ///
    /// While `pending_drop_depth > 0` (an outer caller is still dropping a
    /// detached batch whose destructors may invoke `dl_iterate_phdr`), or when
    /// this pass detaches at least one object, remaining pending IDs are kept
    /// so they are rechecked after the outer batch releases its local scopes.
    #[must_use]
    fn drain_deferred_unloads(&mut self) -> Vec<Arc<DSO>> {
        let mut to_drop = Vec::new();
        if self.phdr_iter_depth > 0 {
            return to_drop;
        }
        let pending = core::mem::take(&mut self.deferred_unloads);
        let mut still_referenced = Vec::new();
        for id in pending {
            if let Some(dso) = self.objects.get(&id)
                && Self::is_unloadable(dso)
            {
                if Arc::strong_count(dso) == 1 {
                    let obj = Arc::clone(dso);
                    self.detach_unloaded(obj, &mut to_drop);
                } else if !still_referenced.contains(&id) {
                    still_referenced.push(id);
                }
            }
        }
        if !to_drop.is_empty() {
            self.pending_drop_depth += 1;
        }
        if !to_drop.is_empty() || self.pending_drop_depth > 0 {
            for id in still_referenced {
                if !self.deferred_unloads.contains(&id) {
                    self.deferred_unloads.push(id);
                }
            }
        }
        to_drop
    }

    /// Returns `true` if `dso` may be unmapped on `dlclose`.
    ///
    /// Objects with a registered TLS master (`tls_module_id != 0`) cannot be
    /// unmapped because `Tcb::append_masters` permanently records raw pointers
    /// into their TLS template image for future `pthread_create` calls.
    #[inline]
    fn is_unloadable(dso: &DSO) -> bool {
        dso.dlopened && dso.tls_module_id == 0
    }

    pub fn load_library(
        &mut self,
        name: Option<&str>,
        resolve: Resolve,
        scope: ScopeKind,
        noload: bool,
    ) -> Result<Arc<DSO>> {
        log::trace!(
            "[ld.so] load_library(name={:?}, resolve={:#?}, scope={:#?}, noload={})",
            name,
            resolve,
            scope,
            noload
        );

        if noload && resolve == Resolve::Now {
            // Do not perform lazy binding anymore.
            // * Check if loaded with Resolve::Now and if so, early return.
            // * If not, resolve all symbols now.
            todo!("resolve symbols now!");
        }

        match name {
            Some(name) => {
                if let Some(id) = self.name_to_object_id_map.get(name) {
                    let obj = self.objects.get(id).unwrap();

                    // We may be upgrading the object from a local scope to the
                    // global scope.
                    if scope == ScopeKind::Global {
                        if self.config.debug_flags.contains(DebugFlags::SCOPES) {
                            eprintln!("[ld.so]: moving {} into the global scope", obj.name);
                        }

                        {
                            let mut global_scope = GLOBAL_SCOPE.write();
                            obj.scope().copy_into(&mut global_scope);
                        }
                        self.scope_debug();
                    }

                    Ok(obj.clone())
                } else if !noload {
                    let parent_runpath = self
                        .objects
                        .get(&ROOT_ID)
                        .and_then(|parent| parent.runpath())
                        .map(|s| s.to_string());

                    Ok(self.load_object(
                        name,
                        parent_runpath.as_deref(),
                        None,
                        true,
                        if self.config.bind_now {
                            Resolve::Now
                        } else {
                            resolve
                        },
                        scope,
                    )?)
                } else {
                    Err(DlError::NotFound)
                }
            }

            None => match self.objects.get(&ROOT_ID) {
                Some(obj) => Ok(obj.clone()),
                None => Err(DlError::NotFound),
            },
        }
    }

    pub fn get_sym(&self, handle: Option<&DSO>, name: &str) -> Option<*mut c_void> {
        let guard;

        if let Some(handle) = handle {
            handle.scope()
        } else {
            guard = GLOBAL_SCOPE.read();
            &guard
        }
        .get_sym(name)
        .map(|(symbol, _, obj)| {
            if symbol.sym_type != elf::STT_TLS {
                symbol.as_ptr()
            } else {
                let mut tls_index = dl_tls_index {
                    ti_module: obj.tls_module_id,
                    ti_offset: symbol.value,
                };

                unsafe { __tls_get_addr(&raw mut tls_index) }
            }
        })
    }

    /// Detaches `obj` (and any dependencies that become unreferenced) from the
    /// linker tables and returns the owning `Arc<DSO>` handles. The caller
    /// must release the linker mutex and pass the handles to
    /// [`complete_unload_batch`], which runs `DT_FINI`/`DT_FINI_ARRAY`
    /// destructors while the link-map entries are still visible to debuggers
    /// and then announces and unmaps the batch under the loader lock.
    #[must_use]
    pub fn unload(&mut self, obj: Arc<DSO>) -> Vec<Arc<DSO>> {
        let mut to_drop = Vec::new();
        if !Self::is_unloadable(&obj) {
            return to_drop;
        }

        if self.phdr_iter_depth > 0 {
            // Defer final unload until all `dl_iterate_phdr` snapshots have
            // been dropped; `obj` is dropped here to release the caller's
            // handle reference.
            if !self.deferred_unloads.contains(&obj.id) {
                self.deferred_unloads.push(obj.id);
            }
            return to_drop;
        }

        self.detach_unloaded(obj, &mut to_drop);
        if !to_drop.is_empty() {
            self.pending_drop_depth += 1;
        }
        to_drop
    }

    fn detach_unloaded(&mut self, obj: Arc<DSO>, to_drop: &mut Vec<Arc<DSO>>) {
        if !Self::is_unloadable(&obj) {
            return;
        }

        log::trace!(
            "[ld.so] unloading {} (sc={}, wc={})",
            obj.name,
            Arc::strong_count(&obj),
            Arc::weak_count(&obj)
        );

        // One for the reference we have and the other for the one in the
        // objects map.
        if Arc::strong_count(&obj) == 2 {
            // Remove from the global scope.
            match *GLOBAL_SCOPE.write() {
                Scope::Global { ref mut objs } => {
                    objs.retain(|o| !Weak::ptr_eq(o, &Arc::downgrade(&obj)));
                }

                _ => unreachable!(),
            }

            let _ = self.objects.remove(&obj.id).unwrap();
            for dep in obj.dependencies() {
                if let Some(&dep_id) = self.name_to_object_id_map.get(*dep)
                    && let Some(dep_obj) = self.objects.get(&dep_id)
                {
                    if !Self::is_unloadable(dep_obj) {
                        continue;
                    }
                    if Arc::strong_count(dep_obj) == 1 {
                        let dep_clone = Arc::clone(dep_obj);
                        self.detach_unloaded(dep_clone, to_drop);
                    } else if !self.deferred_unloads.contains(&dep_id) {
                        // `obj` (queued in `to_drop` below) may hold a strong
                        // reference to `dep_obj` in its local `Scope`; recheck
                        // `dep_id` once `to_drop` is dropped outside the mutex.
                        self.deferred_unloads.push(dep_id);
                    }
                }
            }
            self.name_to_object_id_map.remove(&obj.name);
            assert!(Arc::strong_count(&obj) == 1);
            // Keep the link-map entry until `complete_unload_batch` has run the
            // object's finalizers; it then detaches/announces under the loader
            // lock before unmapping the batch.
            to_drop.push(obj);
        }
    }

    pub fn fini(&self) {
        for obj in self.objects.values() {
            unsafe {
                obj.run_fini();
            }
        }
    }

    fn load_object(
        &mut self,
        path: &str,
        runpath: Option<&str>,
        base_addr: Option<usize>,
        dlopened: bool,
        resolve: Resolve,
        scope: ScopeKind,
    ) -> Result<Arc<DSO>> {
        let resolve = if cfg!(target_arch = "x86_64") {
            resolve
        } else {
            // Lazy binding is not currently supported on non-x86_64 architectures.
            Resolve::Now
        };

        let _debug_state = DebugStateGuard::new();
        let saved_next_object_id = self.next_object_id;
        let saved_next_tls_module_id = self.next_tls_module_id;
        let saved_tls_size = self.tls_size;
        let saved_global_scope_len = match *GLOBAL_SCOPE.read() {
            Scope::Global { ref objs } => objs.len(),
            _ => unreachable!(),
        };

        let result = self.load_object_inner(path, runpath, base_addr, dlopened, resolve, scope);
        if result.is_err() {
            self.restore_load_state(
                saved_next_object_id,
                saved_next_tls_module_id,
                saved_tls_size,
                saved_global_scope_len,
            );
        }
        result
    }

    fn load_object_inner(
        &mut self,
        path: &str,
        runpath: Option<&str>,
        base_addr: Option<usize>,
        dlopened: bool,
        resolve: Resolve,
        scope: ScopeKind,
    ) -> Result<Arc<DSO>> {
        let mut new_objects = Vec::new();
        let mut objects_data = Vec::new();
        let mut tcb_masters = Vec::new();
        let loaded_dso = self.load_objects_recursive(
            path,
            runpath,
            base_addr,
            dlopened,
            &mut new_objects,
            &mut objects_data,
            &mut tcb_masters,
            None,
            scope,
        )?;

        unsafe {
            if !dlopened {
                #[cfg(target_os = "redox")]
                let (tcb, old_tcb, thr_fd) = {
                    use redox_rt::signal::tmp_disable_signals;

                    let old_tcb = Tcb::current().expect("failed to get bootstrap TCB");
                    let thr_fd = (&mut *old_tcb.os_specific.thr_fd.get())
                        .take()
                        .expect("no thread FD present");
                    let new_tcb = Tcb::new(self.tls_size)?; // This actually allocates TCB, TLS and ABI page.

                    // Stash
                    let new_tls_end = new_tcb.generic.tls_end;
                    let new_tls_len = new_tcb.generic.tls_len;
                    let new_tcb_ptr = new_tcb.generic.tcb_ptr;
                    let new_tcb_len = new_tcb.generic.tcb_len;

                    // Unmap just the TCB page.
                    Sys::munmap(
                        core::ptr::from_mut::<Tcb>(new_tcb).cast::<c_void>(),
                        syscall::PAGE_SIZE,
                    )
                    .unwrap();

                    let new_addr = ptr::addr_of!(*new_tcb) as usize;

                    assert_eq!(
                        syscall::syscall5(
                            syscall::SYS_MREMAP,
                            core::ptr::from_mut::<Tcb>(old_tcb) as usize,
                            syscall::PAGE_SIZE,
                            new_addr,
                            syscall::PAGE_SIZE,
                            (syscall::MremapFlags::FIXED | syscall::MremapFlags::KEEP_OLD).bits()
                                | (syscall::MapFlags::PROT_READ | syscall::MapFlags::PROT_WRITE)
                                    .bits(),
                        )
                        .expect("mremap: failed to alias TCB"),
                        new_addr,
                    );
                    // XXX: New TCB is now at the same physical address as the old TCB.

                    let _guard = tmp_disable_signals();
                    // Restore
                    new_tcb.generic.tls_end = new_tls_end;
                    new_tcb.generic.tls_len = new_tls_len;
                    new_tcb.generic.tcb_ptr = new_tcb_ptr;
                    new_tcb.generic.tcb_len = new_tcb_len;

                    drop(_guard);
                    (
                        new_tcb,
                        core::ptr::from_mut::<Tcb>(old_tcb).cast::<c_void>(),
                        thr_fd,
                    )
                };

                #[cfg(not(target_os = "redox"))]
                let tcb = Tcb::new(self.tls_size)?;

                // We are now loading the main program or its dependencies. The TLS for all initially
                // loaded objects reside in the static TLS block. Depending on the architecture, the
                // static TLS block is either placed before the TP or after the TP.
                //
                // Setup the DTVs.
                tcb.setup_dtv(tcb_masters.len());

                for obj in new_objects.iter() {
                    if obj.tls_module_id == 0 {
                        // No TLS for this object.
                        continue;
                    }

                    let dtv_idx = obj.tls_module_id - 1;

                    if cfg!(any(target_arch = "x86", target_arch = "x86_64")) {
                        // Below the TP
                        tcb.dtv_mut()[dtv_idx] = tcb.tls_end.sub(obj.tls_offset);
                    } else {
                        // FIMXE(andypython): Make it above the TP
                        //
                        // tcb.dtv_mut().unwrap()[obj.tls_module_id - 1] =
                        //     tcb_ptr.add(1).cast::<u8>().add(obj.tls_offset);
                        //
                        // FIXME(andypython): https://gitlab.redox-os.org/redox-os/relibc/-/merge_requests/570#note_35788
                        let tls_start = tcb.tls_end.sub(tcb.tls_len);
                        tcb.dtv_mut()[dtv_idx] = tls_start.add(obj.tls_offset);
                    }
                }

                tcb.append_masters(tcb_masters);
                // Copy the master data into the static TLS block.
                tcb.copy_masters().map_err(|_| DlError::Malformed)?;
                tcb.activate(
                    #[cfg(target_os = "redox")]
                    Some(thr_fd),
                );

                #[cfg(target_os = "redox")]
                {
                    // Unmap the old TCB.
                    Sys::munmap(old_tcb, syscall::PAGE_SIZE).unwrap();
                }
            } else {
                let tcb = Tcb::current().expect("failed to get current tcb");

                // TLS variables for dlopen'ed objects are lazily allocated in `__tls_get_addr`.
                tcb.append_masters(tcb_masters);
            }
        }

        for (i, obj) in new_objects.iter().enumerate() {
            obj.relocate(objects_data[i].as_deref(), resolve)
                .map_err(DlError::Relocate)?;
        }

        for obj in new_objects {
            // SAFETY: `obj` and its dependencies have been successfuly loaded.
            unsafe {
                obj.mark_ready();
            }
            self.run_init(&obj);
            self.register_object(obj);
        }

        Ok(loaded_dso)
    }

    /// Restores loader counters and rolls back global-scope additions made by a
    /// failed load.
    fn restore_load_state(
        &mut self,
        next_object_id: usize,
        next_tls_module_id: usize,
        tls_size: usize,
        global_scope_len: usize,
    ) {
        self.next_object_id = next_object_id;
        self.next_tls_module_id = next_tls_module_id;
        self.tls_size = tls_size;
        if let Scope::Global { objs } = &mut *GLOBAL_SCOPE.write() {
            // A load only appends to the global scope. Truncating removes new
            // entries and dependencies promoted by the failed load, while
            // keeping entries that were already global.
            objs.truncate(global_scope_len);
            objs.retain(|obj| obj.strong_count() > 0);
        }
    }

    fn register_object(&mut self, obj: Arc<DSO>) {
        self.name_to_object_id_map.insert(obj.name.clone(), obj.id);
        self.objects.insert(obj.id, obj);
    }

    /// Loads the specified object and all of its dependencies.
    ///
    /// `new_objects` contains any new objects that were loaded. Order is
    /// reverse of how the scope is populated.
    ///
    /// The scope is populated such that the loaded objects are in breadth-first
    /// order. This means that first the requested object is added to the scope,
    /// and then its dependencies are added in the order of their respective
    /// `DT_NEEDED` entries in the requested object. This is done recursively
    /// until all dependencies have been loaded.
    ///
    /// If a dependency has already been loaded, it is *not* added to the scope
    /// nor to `new_objects`.
    #[expect(clippy::too_many_arguments)]
    fn load_objects_recursive(
        &mut self,
        name: &str,
        parent_runpath: Option<&str>,
        base_addr: Option<usize>,
        dlopened: bool,
        new_objects: &mut Vec<Arc<DSO>>,
        objects_data: &mut Vec<Option<Vec<ProgramHeader>>>,
        tcb_masters: &mut Vec<Master>,
        // Scope of the object that caused this object to be loaded.
        dependent_scope: Option<&mut Scope>,
        scope_kind: ScopeKind,
    ) -> Result<Arc<DSO>> {
        // fixme: double lookup slow
        if let Some(id) = self.name_to_object_id_map.get(name) {
            if let Some(obj) = self.objects.get(id) {
                if let Some(scope) = dependent_scope {
                    scope.add(obj);
                    if scope_kind == ScopeKind::Global {
                        GLOBAL_SCOPE.write().add(obj);
                    }
                } else if scope_kind == ScopeKind::Global {
                    GLOBAL_SCOPE.write().add(obj);
                }
                return Ok(obj.clone());
            }
        } else if let Some(obj) = new_objects.iter().find(|o| o.name == name) {
            if let Some(scope) = dependent_scope {
                scope.add(obj);
                if scope_kind == ScopeKind::Global {
                    GLOBAL_SCOPE.write().add(obj);
                }
            } else if scope_kind == ScopeKind::Global {
                GLOBAL_SCOPE.write().add(obj);
            }
            return Ok(obj.clone());
        }

        let debug = self.config.debug_flags.contains(DebugFlags::LOAD);

        if name == "libc.so.6" || name == "libc.so" || name == "/lib/libc.so.1" {
            let (me, master) = DSO::from_raw(
                self.me.base,
                self.me.dyns,
                self.me.phdrs,
                self.next_object_id,
                self.next_tls_module_id,
                self.tls_size.next_multiple_of(16),
            );

            if debug {
                let bounds = me.find_bounds(self.me.phdrs);

                eprintln!(
                    "[ld.so]: loading object: libc.so.6 (aka. ld.so) at {:#x}:{:#x} (pie: {})",
                    bounds.0, bounds.1, me.pie,
                );
            }

            self.tls_size = master.offset;
            self.next_tls_module_id += 1;
            self.next_object_id += 1;

            let obj = Arc::new(me);

            tcb_masters.push(master);
            objects_data.push(None);
            new_objects.push(obj.clone());

            if let Some(dependent_scope) = dependent_scope {
                match scope_kind {
                    ScopeKind::Local => dependent_scope.add(&obj),
                    ScopeKind::Global => GLOBAL_SCOPE.write().add(&obj),
                }
            } else if let ScopeKind::Global = scope_kind {
                GLOBAL_SCOPE.write().add(&obj);
            }

            let mut scope = Scope::local();
            scope.set_owner(Arc::downgrade(&obj));
            obj.scope.call_once(|| scope);

            return Ok(obj);
        }

        let path = self.search_object(name, parent_runpath)?;
        let file = self.read_file(&path)?;
        let data = file.data();
        let (obj, tcb_master, elf) = DSO::new(
            &path,
            data,
            base_addr,
            dlopened,
            self.next_object_id,
            self.next_tls_module_id,
            // Ensure TLS is aligned to 16 bytes for SSE
            self.tls_size.next_multiple_of(16),
        )
        .map_err(|source| {
            let error = DlError::Load {
                path: path.to_string(),
                source,
            };
            if debug {
                eprintln!("[ld.so]: failed to load '{name}': {}", error.report());
            }
            error
        })?;

        if debug {
            eprintln!(
                "[ld.so]: loading object: {} at {:#x}:{:#x} (pie: {})",
                name,
                obj.mmap.as_ref().unwrap().as_ptr() as usize,
                obj.mmap.as_ref().unwrap().as_ptr() as usize + obj.mmap.as_ref().unwrap().size(),
                obj.pie,
            );
        }

        self.next_object_id += 1;

        if let Some(master) = tcb_master {
            if !dlopened {
                self.tls_size = master.offset; // => aligned ph.p_memsz
            }

            tcb_masters.push(master);
            self.next_tls_module_id += 1;
        }

        let runpath = obj.runpath().map(|s| s.to_string());

        let obj = Arc::new(obj);
        let mut scope = Scope::local();

        if let Some(dependent_scope) = dependent_scope {
            dependent_scope.add(&obj);
            if scope_kind == ScopeKind::Global {
                GLOBAL_SCOPE.write().add(&obj);
            }
        } else if let ScopeKind::Global = scope_kind {
            GLOBAL_SCOPE.write().add(&obj);
        }

        for dep_name in obj.dependencies() {
            self.load_objects_recursive(
                dep_name,
                runpath.as_deref(),
                None,
                dlopened,
                new_objects,
                objects_data,
                tcb_masters,
                Some(&mut scope),
                scope_kind,
            )?;
        }

        objects_data.push(Some(elf));
        new_objects.push(obj.clone());

        scope.set_owner(Arc::downgrade(&obj));
        obj.scope.call_once(|| scope);

        Ok(obj)
    }

    fn search_object<'a>(
        &self,
        name: &'a str,
        parent_runpath: Option<&str>,
    ) -> Result<Cow<'a, str>> {
        let debug = self.config.debug_flags.contains(DebugFlags::SEARCH);
        if debug {
            eprintln!("[ld.so]: looking for '{}'", name);
        }

        let result = super::object_search::find(
            name,
            parent_runpath,
            self.config.library_path.as_deref(),
            |path| {
                if debug {
                    eprintln!("[ld.so]: trying path '{path}'");
                }
                accessible(path, F_OK)
            },
        );
        if debug {
            match &result {
                Ok(path) => eprintln!("[ld.so]: found at '{path}'!"),
                Err(_) => eprintln!("[ld.so]: failed to locate '{name}'"),
            }
        }
        result
    }

    fn read_file(&self, path: &str) -> Result<MmapFile> {
        let debug = self.config.debug_flags.contains(DebugFlags::SEARCH);

        let path_c = CString::new(path).map_err(|err| {
            if debug {
                eprintln!("[ld.so]: invalid path '{}': {}", path, err)
            }

            DlError::NotFound
        })?;

        let file = {
            let flags = fcntl::O_RDONLY | fcntl::O_CLOEXEC;
            MmapFile::open(CStr::borrow(&path_c), flags, image::loaded_len).map_err(|err| {
                if debug {
                    eprintln!("[ld.so]: failed to load '{}': {:?}", path, err)
                }
                DlError::Open {
                    path: path.to_string(),
                    operation: err.operation,
                    source: err.source,
                }
            })?
        };

        Ok(file)
    }

    fn run_init(&self, obj: &DSO) {
        use crate::platform::{self, types::c_char};

        if let Some((symbol, SymbolBinding::Global)) = obj.get_sym("__relibc_init_environ") {
            unsafe {
                symbol
                    .as_ptr()
                    .cast::<*mut *mut c_char>()
                    .write(platform::environ);
            }
        }

        obj.run_init();
    }

    fn scope_debug(&self) {
        if self.config.debug_flags.contains(DebugFlags::SCOPES) {
            println!("[ld.so]: =========== SCOPES ==========");
            GLOBAL_SCOPE.read().debug();
            for obj in self.objects.values() {
                obj.scope().debug();
            }
            println!("[ld.so]: ==============================");
        }
    }
}

/// A detached unload batch whose release belongs to the exiting thread and is
/// deferred until all cleanup handlers and pthread key destructors have run.
struct DeferredExitUnload {
    linker: *const Mutex<Linker>,
    batch: Vec<Arc<DSO>>,
}

/// True once the calling thread has started its exit destructor passes.
///
/// While set, [`complete_unload_batch`] queues detached batches instead of
/// unmapping them, so code reached by later cleanup handlers or pthread key
/// destructors stays mapped.
#[thread_local]
static THREAD_IS_EXITING: Cell<bool> = Cell::new(false);

/// Batches detached while this thread is exiting, to be announced and unmapped
/// by [`release_deferred_exit_unloads`] after the last destructor pass.
#[thread_local]
static DEFERRED_EXIT_UNLOADS: RefCell<Vec<DeferredExitUnload>> = RefCell::new(Vec::new());

/// Retained heap capacity of the calling thread's deferred-exit unload queue,
/// for host tests that check release frees the buffer once the queue drains.
#[cfg(test)]
pub(crate) fn deferred_exit_unload_queue_capacity() -> usize {
    DEFERRED_EXIT_UNLOADS.borrow().capacity()
}

/// Marks the calling thread as running its exit destructor passes.
///
/// `exit_current_thread` calls this before the pthread cleanup stack runs. Until
/// [`release_deferred_exit_unloads`] runs, no library unloaded on this thread is
/// unmapped, so pthread cleanup handlers and key destructors that still have to
/// run can execute code in it.
pub(crate) fn begin_thread_exit() {
    THREAD_IS_EXITING.set(true);
}

/// Queues a detached batch for release after the exiting thread's destructor
/// passes.
fn defer_exit_unload(linker: *const Mutex<Linker>, batch: Vec<Arc<DSO>>) {
    if batch.is_empty() {
        return;
    }
    DEFERRED_EXIT_UNLOADS
        .borrow_mut()
        .push(DeferredExitUnload { linker, batch });
}

/// Announces and unmaps every detached batch deferred on the calling thread.
///
/// `run_all_destructors` calls this after all pthread key destructor passes have
/// finished, which is also after `exit_current_thread` finished the pthread
/// cleanup stack. Only then can no pending cleanup handler or key destructor
/// execute code in the deferred libraries. Each batch is released under one
/// loader-lock acquisition: this performs the `_r_debug` rendezvous, removes the
/// link-map entries, unmaps the objects when their last references drop, and
/// balances the pending-drop bookkeeping for this batch and every dependency
/// drained when it drops.
///
/// Dropping a deferred batch can release local-scope references and drain newly
/// unreferenced libraries from `self.deferred_unloads` (including libraries
/// closed normally by another thread). Those newly drained objects always run
/// their finalizers outside the loader lock before their link-map entries are
/// removed and their mappings are unmapped, even when the preceding batch was
/// queued after a `pthread_exit` mid-finalizer.
///
/// Batches are taken from [`DEFERRED_EXIT_UNLOADS`] one at a time. If a
/// dependency finalizer calls `pthread_exit`, the cleanup handler requeues only
/// the active batch and the later queued batches remain in this shared queue
/// for the release pass that `pthread_exit` runs before exiting, instead of
/// being stranded on the abandoned stack. Once the queue is empty, the release
/// pass drops its heap allocation so an exiting worker retains no queue buffer.
///
/// # Safety
///
/// Must only be called by the exiting thread after its last destructor pass, at
/// a point where it holds no loader lock.
pub(crate) unsafe fn release_deferred_exit_unloads() {
    loop {
        // Take only the next batch so later batches stay in the shared queue
        // while a finalizer below may exit the thread through `pthread_exit`.
        let deferred = {
            let mut queue = DEFERRED_EXIT_UNLOADS.borrow_mut();
            if queue.is_empty() {
                // Thread exit does not drop this thread-local, so an emptied
                // vector would leak its heap buffer for every worker that
                // deferred an unload.
                drop(core::mem::take(&mut *queue));
                break;
            }
            queue.remove(0)
        };
        let DeferredExitUnload {
            linker: linker_ptr,
            mut batch,
        } = deferred;
        // SAFETY: the linker was live when the batch was detached and still
        // owns this thread's loader for the rest of the exit sequence.
        let linker = unsafe { &*linker_ptr };
        let mut pending_finalizers = false;
        loop {
            if pending_finalizers {
                // Newly drained objects (dependencies released by this batch's
                // local scopes or deferred closes from peer threads) still run
                // their finalizers outside the loader lock while their link-map
                // entries are still registered, followed by any pthread key
                // destructors those finalizers registered before unmapping.
                batch = run_batch_finalizers(linker_ptr, batch, true);
                if batch.is_empty() {
                    break;
                }
            }
            let mut guard = linker.lock();
            for obj in &batch {
                obj.detach_debug();
            }
            drop(batch);
            batch = guard.finish_drop_and_drain();
            drop(guard);
            if batch.is_empty() {
                break;
            }
            pending_finalizers = true;
        }
    }
}

/// Owns a detached unload batch while finalizers run, so a `pthread_exit` from
/// inside a destructor still releases the batch instead of abandoning it on the
/// exiting thread's stack.
struct UnloadBatchState {
    linker: *const Mutex<Linker>,
    batch: Vec<Arc<DSO>>,
    /// Number of objects whose finalizer has been started. `run_fini_once`
    /// marks an object before calling user code, so objects below this index
    /// must never run a destructor again and objects at or above it never
    /// started one.
    started: usize,
    /// Prevents the thread-exit handler from releasing the batch twice if the
    /// exiting thread's destructor stack walks it more than once.
    released: bool,
}

/// Queues a detached batch when the thread exits from inside one of its
/// finalizers (`pthread_exit`).
///
/// The exiting thread cannot safely run more user destructors, so unstarted
/// objects are marked handled and the batch is moved to this thread's deferred
/// exit queue instead of being detached and unmapped here. Cleanup handlers
/// below this entry and all pthread key destructor passes have not run yet and
/// may execute code in these libraries, so unmapping waits for
/// [`release_deferred_exit_unloads`] after the last destructor pass. Keeping the
/// batch mapped preserves the finalizer-before-`_r_debug`-detach ordering.
extern "C" fn thread_exit_unload_cleanup(arg: *mut c_void) {
    let state = unsafe { &mut *arg.cast::<UnloadBatchState>() };
    if state.released {
        return;
    }
    state.released = true;
    for obj in state.batch.get(state.started..).unwrap_or_default() {
        obj.skip_fini();
    }
    let batch = core::mem::take(&mut state.batch);
    defer_exit_unload(state.linker, batch);
}

/// Runs every finalizer in `batch` outside the loader lock while a thread-exit
/// cleanup handler owns the batch.
///
/// If a finalizer (or, when `run_exit_key_dtors` is set, a pthread key
/// destructor registered by a late dependency finalizer) exits the thread
/// through `pthread_exit`, the handler moves the batch to
/// [`DEFERRED_EXIT_UNLOADS`] instead of stranding it on the exiting thread's
/// stack. When `run_exit_key_dtors` is `true`, any pending pthread key
/// destructors registered by those finalizers run while the batch is still
/// mapped and owned by the cleanup handler, sharing the thread's
/// `PTHREAD_DESTRUCTOR_ITERATIONS` budget. Returns the batch once all
/// finalizers (and any late key destructors) return normally.
fn run_batch_finalizers(
    linker: *const Mutex<Linker>,
    batch: Vec<Arc<DSO>>,
    run_exit_key_dtors: bool,
) -> Vec<Arc<DSO>> {
    let mut state = UnloadBatchState {
        linker,
        batch,
        started: 0,
        released: false,
    };
    let state_ptr: *mut UnloadBatchState = &raw mut state;
    let mut cleanup_entry =
        CleanupLinkedListEntry::new(thread_exit_unload_cleanup, state_ptr.cast::<c_void>());
    // SAFETY: `cleanup_entry` and `state` live on this frame until the handler
    // is popped below, and the handler asserts ownership of the batch before
    // any finalizer can run.
    unsafe {
        __relibc_internal_pthread_cleanup_push((&raw mut cleanup_entry).cast::<c_void>());
    }

    let count = unsafe { (*state_ptr).batch.len() };
    for index in 0..count {
        // SAFETY: every object in the batch is still mapped unless the
        // cleanup handler releases the batch after this thread exits, and the
        // raw pointer access avoids holding a borrow across user code.
        unsafe {
            (*state_ptr).started = index + 1;
            let batch = &(*state_ptr).batch;
            let obj = Arc::as_ptr(&batch[index]);
            (*obj).run_fini_once();
        }
    }

    if run_exit_key_dtors {
        // Run any pthread key destructors registered by the late finalizers
        // above while this batch is still mapped, registered in `_r_debug`, and
        // owned by the cleanup handler.
        unsafe {
            crate::header::pthread::tls::run_pending_destructors();
        }
    }

    // Finalizers returned normally: remove the thread-exit handler without
    // running it.
    unsafe {
        __relibc_internal_pthread_cleanup_pop(0);
    }
    state.released = true;
    core::mem::take(unsafe { &mut (*state_ptr).batch })
}

/// Finishes a detached unload batch returned by [`Linker::unload`],
/// [`Linker::end_phdr_iter`], or [`Linker::finish_drop_and_drain`].
///
/// Runs every object's `DT_FINI`/`DT_FINI_ARRAY` finalizers without holding the
/// loader lock, while each object is still mapped and its `_r_debug` link-map
/// entry is still registered and the debugger state is consistent. A debugger
/// therefore keeps the object's symbols and breakpoints available until its
/// destructors have actually run. The batch is owned by a thread-exit cleanup
/// handler for the duration of the finalizers, so a destructor that calls
/// `pthread_exit` still detaches and unmaps the already-finalized objects and
/// restores the pending-drop bookkeeping. On normal return the function
/// acquires the loader lock once for the whole batch to announce
/// `RtDelete`/`RtConsistent`, remove the link-map entries, and unmap the
/// objects, and returns the next detached batch (dependencies released when
/// this batch dropped) for the caller to repeat.
///
/// If this thread is exiting (after `begin_thread_exit`), the batch is queued
/// for release by `release_deferred_exit_unloads` instead, because cleanup
/// handlers and pthread key destructors that still have to run may execute code
/// in it. Because every finalizer returned normally, that release runs any
/// dependency finalizers the batch's local scopes kept alive once the batch
/// drops.
pub fn complete_unload_batch(linker: &Mutex<Linker>, batch: Vec<Arc<DSO>>) -> Vec<Arc<DSO>> {
    if batch.is_empty() {
        return Vec::new();
    }
    let batch = run_batch_finalizers(core::ptr::from_ref(linker), batch, false);
    if THREAD_IS_EXITING.get() {
        defer_exit_unload(core::ptr::from_ref(linker), batch);
        return Vec::new();
    }
    let mut linker = linker.lock();
    for obj in &batch {
        obj.detach_debug();
    }
    drop(batch);
    linker.finish_drop_and_drain()
}

// GOT[1] = object_id
// GOT[2] = __plt_resolve_trampoline
//
// The stubs in .plt will push the relocation index and the object pointer onto
// the stack and jump to [`__plt_resolve_trampoline`]. The trampoline will then
// call this function to resolve the symbol and update the respective GOT entry.
// The trampoline will then jump to the resolved symbol.
//
// FIXME(andypython): 32-bit
#[cfg(target_pointer_width = "64")]
extern "C" fn __plt_resolve_inner(obj: *const DSO, relocation_index: c_uint) -> *mut c_void {
    let obj = unsafe { &*obj };
    let obj_base = obj.base as usize;
    let jmprel = obj.dynamic.jmprel;

    let rela = unsafe { &*(jmprel as *const Rela).add(relocation_index as usize) };
    assert_eq!(rela.r_type(NativeEndian, false), elf::R_X86_64_JUMP_SLOT);

    let sym = obj
        .dynamic
        .symbol(rela.symbol(NativeEndian, false).unwrap())
        .expect("symbol not found");
    assert_ne!(sym.st_name(NativeEndian), 0);

    let name = core::str::from_utf8(
        obj.dynamic
            .dynstrtab
            .get(sym.st_name(NativeEndian))
            .unwrap(),
    )
    .expect("non utf8 symbol name");

    let resolved = resolve_sym(name, &[&GLOBAL_SCOPE.read(), obj.scope()])
        .map(|(sym, _, _)| sym)
        .unwrap_or_else(|| panic!("symbol '{name}' not found"))
        .as_ptr();

    let ptr = if obj.pie {
        (obj_base as u64 + rela.r_offset(NativeEndian)) as *mut u64
    } else {
        rela.r_offset(NativeEndian) as *mut u64
    };
    #[cfg(feature = "trace_tls")]
    log::trace!("@plt: {} -> *mut {:p}", name, ptr);

    unsafe { *ptr = resolved as u64 }
    resolved
}

unsafe extern "C" {
    pub(super) fn __plt_resolve_trampoline() -> usize;
}

#[cfg(target_arch = "x86_64")]
core::arch::global_asm!(
    "
.global __plt_resolve_trampoline
.hidden __plt_resolve_trampoline
__plt_resolve_trampoline:
    push    rsi
    push    rdi
 
    mov     rdi, qword ptr [rsp + 0x10]
    mov     rsi, qword ptr [rsp + 0x18]

    // stash the floating point argument registers
    sub     rsp, 128
    movdqu  [rsp + 0x00], xmm0
    movdqu  [rsp + 0x10], xmm1
    movdqu  [rsp + 0x20], xmm2
    movdqu  [rsp + 0x30], xmm3
    movdqu  [rsp + 0x40], xmm4
    movdqu  [rsp + 0x50], xmm5
    movdqu  [rsp + 0x60], xmm6
    movdqu  [rsp + 0x70], xmm7

    push   rax
    push   rcx
    push   rdx
    push   r8
    push   r9
    push   r10

    push   rbp
    mov    rbp, rsp
    and    rsp, 0xfffffffffffffff0
    call   {__plt_resolve_inner}
    mov    r11, rax
    mov    rsp, rbp
    pop    rbp

    pop    r10
    pop    r9
    pop    r8
    pop    rdx
    pop    rcx
    pop    rax

    movdqu  xmm7, [rsp + 0x70]
    movdqu  xmm6, [rsp + 0x60]
    movdqu  xmm5, [rsp + 0x50]
    movdqu  xmm4, [rsp + 0x40]
    movdqu  xmm3, [rsp + 0x30]
    movdqu  xmm2, [rsp + 0x20]
    movdqu  xmm1, [rsp + 0x10]
    movdqu  xmm0, [rsp + 0x00]
    add     rsp, 128

    pop    rdi
    pop    rsi

    add    rsp, 0x10
    jmp    r11

    ud2
.size __plt_resolve_trampoline, . - __plt_resolve_trampoline
",
    __plt_resolve_inner = sym __plt_resolve_inner
);

#[cfg(target_arch = "x86")]
core::arch::global_asm!(
    "
.global __plt_resolve_trampoline
.hidden __plt_resolve_trampoline
__plt_resolve_trampoline:
    ud2
.size __plt_resolve_trampoline, . - __plt_resolve_trampoline
    "
);

#[cfg(target_arch = "aarch64")]
core::arch::global_asm!(
    "
.global __plt_resolve_trampoline
.hidden __plt_resolve_trampoline
__plt_resolve_trampoline:
    udf #0
.size __plt_resolve_trampoline, . - __plt_resolve_trampoline
    "
);

#[cfg(target_arch = "riscv64")]
core::arch::global_asm!(
    "
.global __plt_resolve_trampoline
.hidden __plt_resolve_trampoline
__plt_resolve_trampoline:
    unimp
.size __plt_resolve_trampoline, . - __plt_resolve_trampoline
    "
);
