//! User address spaces, virtual grants and their page-table/ownership lifetimes.
//!
//! Optional `trace_mm` records map, protection and unmap API results while holding the
//! target space's write lock. They describe requests and results, including partial errors,
//! rather than a complete journal of every grant mutation.

use alloc::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
    vec::Vec,
};
use arrayvec::ArrayVec;
use core::{
    cmp,
    fmt::Debug,
    mem::ManuallyDrop,
    num::NonZeroUsize,
    ops::{Bound, Deref},
    sync::atomic::Ordering,
};
use rmm::{
    Arch as _, FrameAllocator, FrameCount, PageFlush, PhysicalAddress, Unmapped, UnmappedSpan,
};
use smallvec::SmallVec;
use syscall::{error::*, flag::MapFlags, GrantFlags, MunmapFlags, NumaMemoryPolicy};

use crate::{
    context::file::LockedFileDescription,
    cpu_set::LogicalCpuSet,
    memory::{
        deallocate_contiguous, deallocate_frame, free_table_frame, get_page_info, init_frame,
        physmap_run::{self, RunFlush},
        the_zeroed_frame,
        tlb::{TlbAcks, TlbInvalidation},
        AddRefError, Enomem, Frame, Page, PageFlags, PageInfo, PageMapper, RaiiFrame, RefCount,
        RefKind, RmmA, TableKind, TheFrameAllocator, VirtualAddress, PAGE_SIZE,
    },
    percpu::PercpuBlock,
    scheme::KernelSchemes,
    sync::{
        CleanLockToken, LockToken, RwLock, RwLockReadGuard, RwLockUpgradableGuard,
        RwLockWriteGuard, L4, L5,
    },
};

use super::context::HardBlockedReason;

pub const MMAP_MIN_DEFAULT: usize = PAGE_SIZE;

pub fn page_flags(flags: MapFlags) -> PageFlags<RmmA> {
    PageFlags::new()
        .user(user_accessible(flags))
        .execute(flags.contains(MapFlags::PROT_EXEC))
        .write(flags.contains(MapFlags::PROT_WRITE))
    //TODO: PROT_READ
}
/// Whether pages mapped with `flags` may be touched from user mode.
///
/// Ferric Oxide: with the `prot_none` feature, PROT_NONE pages are mapped without the user bit,
/// so any user access faults and the fault is never resolved. Upstream maps them readable.
fn user_accessible(flags: MapFlags) -> bool {
    !cfg!(feature = "prot_none")
        || flags.intersects(MapFlags::PROT_READ | MapFlags::PROT_WRITE | MapFlags::PROT_EXEC)
}
pub fn map_flags(page_flags: PageFlags<RmmA>) -> MapFlags {
    if !page_flags.has_user() {
        return MapFlags::empty();
    }
    let mut flags = MapFlags::PROT_READ;
    if page_flags.has_write() {
        flags |= MapFlags::PROT_WRITE;
    }
    if page_flags.has_execute() {
        flags |= MapFlags::PROT_EXEC;
    }
    flags
}

/// Ordered interval-coalesced per-page reference lease shared across `fork`
/// (`try_clone`) and partial `munmap` splits of a single scheme `MmapPrep`
/// reservation.
///
/// Storing sorted, disjoint intervals `start_page -> (end_page, refs)` in a
/// `BTreeMap` keeps lease creation O(1) memory (avoiding kernel heap growth
/// panics on large mappings) and keeps sparse unmaps O(k + log N) by visiting
/// only the intervals overlapping the requested range.
///
/// Ensures the backing scheme receives `kfunmap` for each page range exactly
/// once — when the last address space holding that page unmaps it — while
/// preserving whether the original reservation was shared-writable even if a
/// surviving view was later downgraded via `mprotect(PROT_READ)`.
#[derive(Debug)]
pub struct FmapLease {
    segments: spin::Mutex<BTreeMap<usize, (usize, usize)>>,
    orig_writable: bool,
}

impl FmapLease {
    /// Creates a new lease covering `page_count` pages starting at byte `base_offset`.
    pub fn new(base_offset: usize, page_count: usize, orig_writable: bool) -> Self {
        let start_page = base_offset / PAGE_SIZE;
        let end_page = start_page.saturating_add(page_count);
        let mut segments = BTreeMap::new();
        if page_count > 0 {
            segments.insert(start_page, (end_page, 1));
        }
        Self {
            segments: spin::Mutex::new(segments),
            orig_writable,
        }
    }

    /// Returns whether the original mapping reservation was shared-writable.
    pub fn orig_writable(&self) -> bool {
        self.orig_writable
    }

    /// Increments the per-page lease count for `page_count` pages starting at
    /// file page `first_page`.
    pub fn acquire_range(&self, first_page: usize, page_count: usize) {
        let _ = self.adjust_range(first_page, page_count, true);
    }

    /// Decrements the per-page lease count for `page_count` pages starting at
    /// file page `first_page` and returns every contiguous `(byte_offset, byte_len)`
    /// slice whose count just dropped to zero.
    pub fn release_range(&self, first_page: usize, page_count: usize) -> Vec<(usize, usize)> {
        self.adjust_range(first_page, page_count, false)
            .into_iter()
            .map(|(start, end)| {
                (
                    start.saturating_mul(PAGE_SIZE),
                    end.saturating_sub(start).saturating_mul(PAGE_SIZE),
                )
            })
            .collect()
    }

    fn adjust_range(
        &self,
        first_page: usize,
        page_count: usize,
        acquire: bool,
    ) -> SmallVec<[(usize, usize); 2]> {
        let req_start = first_page;
        let req_end = first_page.saturating_add(page_count);
        if req_start >= req_end {
            return SmallVec::new();
        }
        let mut map = self.segments.lock();

        // Collect only the intervals overlapping `[req_start, req_end)`:
        // at most one interval starting before `req_start` with `end > req_start`,
        // plus every interval whose start falls inside `req_start..req_end`.
        let mut overlapping: SmallVec<[(usize, usize, usize); 4]> = SmallVec::new();
        if let Some((&s, &(e, r))) = map.range(..req_start).next_back()
            && e > req_start
        {
            overlapping.push((s, e, r));
        }
        for (&s, &(e, r)) in map.range(req_start..req_end) {
            overlapping.push((s, e, r));
        }
        if overlapping.is_empty() {
            return SmallVec::new();
        }
        for &(s, _, _) in &overlapping {
            map.remove(&s);
        }

        let mut pieces: SmallVec<[(usize, usize, usize); 4]> = SmallVec::new();
        let mut released: SmallVec<[(usize, usize); 2]> = SmallVec::new();

        for (s, e, r) in overlapping {
            if s < req_start {
                pieces.push((s, req_start, r));
            }
            let ov_start = s.max(req_start);
            let ov_end = e.min(req_end);
            let new_refs = if acquire {
                r.saturating_add(1)
            } else {
                r.saturating_sub(1)
            };
            if new_refs > 0 {
                pieces.push((ov_start, ov_end, new_refs));
            } else if let Some(last) = released.last_mut()
                && last.1 == ov_start
            {
                last.1 = ov_end;
            } else {
                released.push((ov_start, ov_end));
            }
            if e > req_end {
                pieces.push((req_end, e, r));
            }
        }

        // Re-insert changed pieces and coalesce with immediate neighbors.
        for (mut s, mut e, r) in pieces {
            if let Some((&prev_s, &(prev_e, prev_r))) = map.range(..s).next_back()
                && prev_e == s
                && prev_r == r
            {
                map.remove(&prev_s);
                s = prev_s;
            }
            if let Some((&next_s, &(next_e, next_r))) = map.range(e..).next()
                && next_s == e
                && next_r == r
            {
                map.remove(&next_s);
                e = next_e;
            }
            map.insert(s, (e, r));
        }
        released
    }
}

pub struct UnmapResult {
    pub file_desc: Option<GrantFileRef>,
    pub size: usize,
    pub flags: MunmapFlags,
    pub extra_ranges: Vec<(usize, usize)>,
}
pub type UnmapVec = SmallVec<[UnmapResult; 16]>;

impl UnmapResult {
    pub fn unmap(mut self, token: &mut CleanLockToken) -> Result<()> {
        let Some(GrantFileRef {
            base_offset,
            description,
        }) = self.file_desc.take()
        else {
            return Ok(());
        };

        // TODO: This is not ideal, the lock must be held until try_close(), however that would break borrowing rules.
        // Proper unmap operation would be a recursive operation, since closing a file can trigger another unmap().
        // We should refactor Result of munmap() to handle unmap and closing files recursively.
        let (scheme_res, number) = {
            let desc = description.write(token.token());
            (desc.scheme_ref.upgrade(), desc.number)
        };

        let mut funmap_result: Result<()> = Ok(());
        if self.size > 0 || !self.extra_ranges.is_empty() {
            match scheme_res {
                Ok(scheme) => {
                    if self.size > 0 {
                        funmap_result =
                            scheme.kfunmap(number, base_offset, self.size, self.flags, token);
                    }
                    for (off, sz) in self.extra_ranges {
                        let r = scheme.kfunmap(number, off, sz, self.flags, token);
                        if funmap_result.is_ok() {
                            funmap_result = r;
                        }
                    }
                }
                Err(err) => funmap_result = Err(err),
            }
        }

        if let Ok(fd) = Arc::try_unwrap(description) {
            fd.into_inner().try_close(token)?;
        }
        funmap_result?;

        Ok(())
    }
}

/// Ferric Oxide: the size in bytes of a grant of `page_count` pages, after checking that the
/// grant would stay in user space.
///
/// Every grant lies in `[0, USER_END_OFFSET)`, and the grant table only tracks free holes
/// there. A span outside it is either dropped from the hole bookkeeping or enters it with a
/// wrapped end, and a later selection then hands out pages that a grant already occupies,
/// which trips the overlap assertion in `UserGrants::insert`. The syscall fuzzer reached that
/// through `fmap` of a descriptor with `MAP_FIXED` at 0xffff_ffff_ffff_f000 and through
/// `mremap` to the same address. `mmap` and `r#move` both insert grants, so the rule lives
/// here rather than in each of them.
///
/// # Errors
///
/// `ENOMEM` if the size overflows or does not fit in user space at all, `EINVAL` if a fixed
/// `base` would put the end past `USER_END_OFFSET`.
fn grant_span_size(page_count: usize, base: Option<Page>, flags: MapFlags) -> Result<usize> {
    let Some(size) = page_count.checked_mul(PAGE_SIZE) else {
        return Err(Error::new(ENOMEM));
    };
    if size > crate::USER_END_OFFSET {
        return Err(Error::new(ENOMEM));
    }
    let fixed =
        flags.contains(MapFlags::MAP_FIXED) || flags.contains(MapFlags::MAP_FIXED_NOREPLACE);
    if let Some(base) = base
        && fixed
        && PageSpan::validate(base.start_address(), size).is_none()
    {
        return Err(Error::new(EINVAL));
    }
    Ok(size)
}

/// Ferric Oxide: records an `mm.replace`: a fixed mapping removed what was in `span` of the
/// address space `mapper` translates, with `result`, before installing its own grant.
fn trace_replace(mapper: &PageMapper, span: PageSpan, result: &Result<UnmapVec>) {
    #[cfg(not(feature = "trace"))]
    let _ = (mapper, span, result);
    crate::trace::trace_event!(
        ferric_trace::kernel::MM_REPLACE,
        mapper.table().phys().data(),
        span.base.start_address().data(),
        span.count,
        Error::mux(result.as_ref().map(|_| 0).map_err(|err| *err)),
    );
}

/// Ferric Oxide: records an `mm.clone_skip`: a clone into the space `new` translates did not
/// keep the grant of `pages` at `base` from the space `src` translates.
fn trace_clone_skip(src: &PageMapper, new: &PageMapper, base: Page, pages: usize) {
    #[cfg(not(feature = "trace"))]
    let _ = (src, new, base, pages);
    crate::trace::trace_event!(
        ferric_trace::kernel::MM_CLONE_SKIP,
        src.table().phys().data(),
        new.table().phys().data(),
        base.start_address().data(),
        pages,
    );
}

/// Ferric Oxide: how many grants `grants` holds and how many pages they span, for the
/// `mm.clone` and `mm.destroy` records.
#[cfg(feature = "trace")]
fn grant_totals(grants: &UserGrants) -> (usize, usize) {
    grants.iter().fold((0, 0), |(count, pages), (_, info)| {
        (
            count.saturating_add(1),
            pages.saturating_add(info.page_count),
        )
    })
}

#[derive(Debug)]
pub struct AddrSpaceWrapper {
    pub inner: RwLock<L5, AddrSpace>,
    pub used_by: LogicalCpuSet,
}
impl AddrSpaceWrapper {
    pub fn new() -> Result<Arc<Self>> {
        Ok(Arc::new(Self {
            inner: RwLock::new(AddrSpace::new()?),
            used_by: LogicalCpuSet::empty(),
        }))
    }
    pub fn acquire_read<'a>(
        &'a self,
        lock_token: LockToken<'a, L4>,
    ) -> RwLockReadGuard<'a, L5, AddrSpace> {
        self.inner.read(lock_token)
    }
    pub fn acquire_upgradeable_read<'a>(
        &'a self,
        lock_token: LockToken<'a, L4>,
    ) -> RwLockUpgradableGuard<'a, L5, AddrSpace> {
        self.inner.upgradeable_read(lock_token)
    }
    pub fn acquire_write<'a>(
        &'a self,
        lock_token: LockToken<'a, L4>,
    ) -> RwLockWriteGuard<'a, L5, AddrSpace> {
        self.inner.write(lock_token)
    }
    pub unsafe fn acquire_reupgradeable_read<'a>(
        &'a self,
        lock_token: LockToken<'a, L5>,
    ) -> RwLockUpgradableGuard<'a, L5, AddrSpace> {
        unsafe { self.inner.reupgradeable_read(lock_token) }
    }
    pub unsafe fn acquire_rewrite<'a>(
        &'a self,
        lock_token: LockToken<'a, L5>,
    ) -> RwLockWriteGuard<'a, L5, AddrSpace> {
        unsafe { self.inner.rewrite(lock_token) }
    }
    pub fn into_drop(self, token: &mut CleanLockToken) {
        self.inner.into_inner().into_drop(token);
    }
}

#[derive(Debug)]
pub struct AddrSpace {
    pub table: Table,
    pub grants: UserGrants,
    /// Lowest offset for mmap invocations where the user has not already specified the offset
    /// (using MAP_FIXED/MAP_FIXED_NOREPLACE). Cf. Linux's `/proc/sys/vm/mmap_min_addr`, but with
    /// the exception that we have a memory safe kernel which doesn't have to protect itself
    /// against null pointers, so fixed mmaps to address zero are still allowed.
    pub mmap_min: usize,
    /// Ferric Oxide: the ELF images its loaders recorded, for `/scheme/sys/proc`.
    #[cfg(feature = "sys_proc")]
    pub images: Vec<ferric_procinfo::Image>,
    /// Ferric Oxide: shared Linux `brk(2)` data segment start address (`0` until
    /// initialized), stored on `AddrSpace` so `CLONE_VM` threads share one break.
    #[cfg(feature = "linux_abi")]
    pub linux_brk_base: usize,
    /// Ferric Oxide: shared Linux `brk(2)` current program break.
    #[cfg(feature = "linux_abi")]
    pub linux_brk_current: usize,
}
impl AddrSpaceWrapper {
    /// Attempt to clone an existing address space so that all mappings are copied (CoW).
    /// Optional `mm.clone` tracing records the result before releasing the source's lock.
    ///
    /// # Errors
    /// Returns `ENOMEM` when the new address space or its mappings cannot be allocated.
    pub fn try_clone(&self, token: &mut CleanLockToken) -> Result<Arc<AddrSpaceWrapper>> {
        let mut token = token.token();
        let mut guard = self.acquire_write(token.downgrade());
        let guard = &mut *guard;

        #[cfg_attr(
            not(feature = "trace"),
            expect(unused_mut, reason = "only the mm.clone record looks into the result")
        )]
        let mut result = self.clone_grants(guard);
        crate::trace::trace_event!(
            ferric_trace::kernel::MM_CLONE,
            guard.table.utable.table().phys().data(),
            Self::new_space(&mut result).map_or(0, |new| new.table.utable.table().phys().data()),
            Self::new_space(&mut result).map_or(0, |new| grant_totals(&new.grants).0),
            Self::new_space(&mut result).map_or(0, |new| grant_totals(&new.grants).1),
            Error::mux(result.as_ref().map(|_| 0).map_err(|err| *err)),
        );
        result
    }
    /// Ferric Oxide: the address space `try_clone` just made, which nothing else holds yet.
    #[cfg(feature = "trace")]
    fn new_space(result: &mut Result<Arc<AddrSpaceWrapper>>) -> Option<&mut AddrSpace> {
        result
            .as_mut()
            .ok()
            .and_then(Arc::get_mut)
            .map(|new| new.inner.get_mut())
    }
    /// Copies the grants of `guard` into a new address space (the body of `try_clone`).
    fn clone_grants(&self, guard: &mut AddrSpace) -> Result<Arc<AddrSpaceWrapper>> {
        let mut new_arc = AddrSpaceWrapper::new()?;

        let new =
            Arc::get_mut(&mut new_arc).expect("expected new address space Arc not to be aliased");

        let _this_mapper = &mut guard.table.utable;
        let this_mapper = &mut guard.table.utable;
        let mut this_flusher = Flusher::with_cpu_set(&self.used_by);

        for (grant_base, grant_info) in guard.grants.iter() {
            let new_grant = match grant_info.provider {
                // No, your temporary UserScheme mappings will not be kept across forks.
                Provider::External {
                    is_pinned_userscheme_borrow: true,
                    ..
                }
                | Provider::AllocatedShared {
                    is_pinned_userscheme_borrow: true,
                    ..
                } => None,

                // No, physically contiguous driver memory won't either.
                Provider::Allocated {
                    phys_contiguous: true,
                    ..
                } => None,

                Provider::PhysBorrowed { base } => Some(Grant::physmap(
                    base,
                    PageSpan::new(grant_base, grant_info.page_count),
                    grant_info.flags,
                    &mut new.inner.get_mut().table.utable,
                    &mut NopFlusher,
                )?),
                Provider::Allocated {
                    ref cow_file_ref,
                    ref cow_lease,
                    phys_contiguous: false,
                } => {
                    let copied = Grant::copy_mappings(
                        grant_base,
                        grant_base,
                        grant_info.page_count,
                        grant_info.flags,
                        this_mapper,
                        &mut new.inner.get_mut().table.utable,
                        &mut this_flusher,
                        &mut NopFlusher,
                        CopyMappingsMode::Owned {
                            cow_file_ref: cow_file_ref.clone(),
                            cow_lease: cow_lease.clone(),
                        },
                    )?;
                    if let (Some(file_ref), Some(lease)) = (cow_file_ref, cow_lease) {
                        lease.acquire_range(file_ref.base_offset / PAGE_SIZE, grant_info.page_count);
                    }
                    Some(copied)
                }
                // TODO: Merge Allocated and AllocatedShared, and make CopyMappingsMode a field?
                Provider::AllocatedShared {
                    is_pinned_userscheme_borrow: false,
                } => Some(Grant::copy_mappings(
                    grant_base,
                    grant_base,
                    grant_info.page_count,
                    grant_info.flags,
                    this_mapper,
                    &mut new.inner.get_mut().table.utable,
                    &mut this_flusher,
                    &mut NopFlusher,
                    CopyMappingsMode::Borrowed,
                )?),

                // MAP_SHARED grants are retained by reference, across address space clones (the
                // "fork" analogue from monolithic kernels).
                Provider::External {
                    ref address_space,
                    src_base,
                    ..
                } => Some(Grant::borrow_grant(
                    Arc::clone(address_space),
                    src_base,
                    grant_base,
                    grant_info,
                    &mut new.inner.get_mut().table.utable,
                    &mut NopFlusher,
                    false,
                )?),
                Provider::FmapBorrowed {
                    ref file_ref,
                    ref lease,
                    ..
                } if grant_info.mapped => {
                    let copied = Grant::copy_mappings(
                        grant_base,
                        grant_base,
                        grant_info.page_count,
                        grant_info.flags,
                        this_mapper,
                        &mut new.inner.get_mut().table.utable,
                        &mut this_flusher,
                        &mut NopFlusher,
                        CopyMappingsMode::FmapBorrowed {
                            file_ref: file_ref.clone(),
                            lease: lease.clone(),
                        },
                    )?;
                    if let Some(lease) = lease {
                        lease.acquire_range(file_ref.base_offset / PAGE_SIZE, grant_info.page_count);
                    }
                    Some(copied)
                }
                Provider::FmapBorrowed { .. } => None,
            };
            // Ferric Oxide: the journal names each grant the copy leaves out (`mm.clone_skip`).
            let Some(new_grant) = new_grant else {
                trace_clone_skip(
                    this_mapper,
                    &new.inner.get_mut().table.utable,
                    grant_base,
                    grant_info.page_count,
                );
                continue;
            };

            new.inner.get_mut().grants.insert(new_grant);
        }
        #[cfg(feature = "sys_proc")]
        new.inner.get_mut().images.clone_from(&guard.images);
        #[cfg(feature = "linux_abi")]
        {
            new.inner.get_mut().linux_brk_base = guard.linux_brk_base;
            new.inner.get_mut().linux_brk_current = guard.linux_brk_current;
        }
        Ok(new_arc)
    }
    /// Changes permissions on the grants overlapping `requested_span`.
    ///
    /// Earlier grants can have changed when a later grant refuses the request. Optional
    /// `mm.protect` tracing records that result before releasing the address-space lock.
    ///
    /// # Errors
    /// Returns `EBUSY` for a pinned grant or `EACCES` for permissions a grant cannot have.
    pub fn mprotect(
        &self,
        requested_span: PageSpan,
        flags: MapFlags,
        token: &mut CleanLockToken,
    ) -> Result<()> {
        let mut token = token.token();
        let mut guard = self.acquire_write(token.downgrade());
        let guard = &mut *guard;

        let result = (|| {
            // Ferric Oxide: a device loses write access along with the process, before the call
            // returns and while the address space is locked (scheme/iommu.rs). Done first, so it
            // also holds when a later grant fails.
            #[cfg(iommu_enabled)]
            if !flags.contains(MapFlags::PROT_WRITE) {
                crate::scheme::iommu::narrow(self, requested_span);
            }

            let mapper = &mut guard.table.utable;
            let mut flusher = Flusher::with_cpu_set(&self.used_by);

            // TODO: Remove allocation (might require BTreeMap::set_key or interior mutability).
            let regions = guard
                .grants
                .conflicts(requested_span)
                .map(|(base, info)| {
                    if info.is_pinned() {
                        Err(Error::new(EBUSY))
                    } else {
                        Ok(PageSpan::new(base, info.page_count))
                    }
                })
                .collect::<Vec<_>>();

            for grant_span_res in regions {
                let grant_span = grant_span_res?;

                let grant = guard
                    .grants
                    .remove_containing(grant_span.base)
                    .expect("grant cannot magically disappear while we hold the lock!");
                //crate::info!("Mprotecting {:#?} to {:#?} in {:#?}", grant, flags, grant_span);
                let intersection = grant_span.intersection(requested_span);

                let (before, mut grant, after) = grant
                    .extract(intersection)
                    .expect("failed to extract grant");
                //crate::info!("Sliced into\n\n{:#?}\n\n{:#?}\n\n{:#?}", before, grant, after);

                if let Some(before) = before {
                    guard.grants.insert(before);
                }
                // FIXME: andypython: should this be done at the end?
                if let Some(after) = after {
                    guard.grants.insert(after);
                }

                if !grant.info.can_have_flags(flags) {
                    guard.grants.insert(grant);
                    return Err(Error::new(EACCES));
                }

                let new_flags = grant
                    .info
                    .flags()
                    // TODO: Require a capability in order to map executable memory?
                    .user(user_accessible(flags))
                    .execute(flags.contains(MapFlags::PROT_EXEC))
                    .write(flags.contains(MapFlags::PROT_WRITE));

                // TODO: Allow enabling/disabling read access on architectures which allow it. On
                // x86_64 with protection keys (although only enforced by userspace), and AArch64 (I
                // think), execute-only memory is also supported.

                grant.remap(mapper, &mut flusher, new_flags);
                //crate::info!("Mprotect grant became {:#?}", grant);
                guard.grants.insert(grant);
            }
            Ok(())
        })();
        crate::trace::trace_event!(
            ferric_trace::kernel::MM_PROTECT,
            guard.table.utable.table().phys().data(),
            requested_span.base.start_address().data(),
            requested_span.count,
            flags.bits(),
            Error::mux(result.map(|_| 0)),
        );
        result
    }
    /// Unmaps overlapping grants and returns deferred scheme notifications; holes are allowed.
    /// Optional `mm.unmap` tracing precedes those notifications and the lock release.
    ///
    /// # Errors
    /// Returns `EBUSY` for a pinned grant unless `unpin`, or `EINVAL` when a grant cannot
    /// be extracted. Earlier grants may already have been unmapped on failure.
    #[must_use = "needs to notify files"]
    pub fn munmap(
        &self,
        requested_span: PageSpan,
        unpin: bool,
        token: &mut CleanLockToken,
    ) -> Result<UnmapVec> {
        let mut guard = self.acquire_write(token.downgrade());
        let guard = &mut *guard;

        let mut flusher = Flusher::with_cpu_set(&self.used_by);
        let result = AddrSpace::munmap_inner(
            &mut guard.grants,
            &mut guard.table.utable,
            &mut flusher,
            requested_span,
            unpin,
        );
        // Ferric Oxide: take down DMA mappings of the unmapped memory (scheme/iommu.rs).
        #[cfg(iommu_enabled)]
        crate::scheme::iommu::release(self, requested_span);
        drop(flusher);
        crate::trace::trace_event!(
            ferric_trace::kernel::MM_UNMAP,
            guard.table.utable.table().phys().data(),
            requested_span.base.start_address().data(),
            requested_span.count,
            unpin,
            Error::mux(result.as_ref().map(|_| 0).map_err(|err| *err)),
        );
        result
    }
    /// Ferric Oxide: atomically initializes, grows, or shrinks the Linux
    /// `brk(2)` program break together with its anonymous page mappings under
    /// a single write hold of `AddrSpace`, so concurrent `CLONE_VM` threads
    /// and `fork` (`try_clone`) always observe consistent break/mapping state.
    #[cfg(feature = "linux_abi")]
    pub fn linux_brk_update(
        self: &Arc<Self>,
        new_brk: usize,
        seed: usize,
        token: &mut CleanLockToken,
    ) -> Result<(usize, Option<UnmapVec>)> {
        let mut l0 = token.token();
        let mut guard = self.acquire_write(l0.downgrade());
        let guard = &mut *guard;

        if guard.linux_brk_base == 0 {
            if seed != 0 {
                guard.linux_brk_base = seed;
                guard.linux_brk_current = seed;
            } else {
                let flags = MapFlags::MAP_PRIVATE | MapFlags::PROT_READ | MapFlags::PROT_WRITE;
                let count = NonZeroUsize::new(1).ok_or(Error::new(EINVAL))?;
                let page = guard.mmap(
                    self,
                    None,
                    count,
                    flags,
                    None,
                    |dst_page, pf, mapper, flusher| {
                        Grant::zeroed(PageSpan::new(dst_page, 1), pf, mapper, flusher, false)
                            .map_err(|_| Error::new(ENOMEM))
                    },
                )?;
                let mapped = page.start_address().data();
                let end = mapped.checked_add(PAGE_SIZE).ok_or(Error::new(ENOMEM))?;
                guard.linux_brk_base = mapped;
                guard.linux_brk_current = end;
            }
        }

        let base = guard.linux_brk_base;
        let current = guard.linux_brk_current;
        if new_brk == 0 || new_brk < base {
            return Ok((current, None));
        }

        let mask = PAGE_SIZE.saturating_sub(1);
        let Some(old_page_end) = current.checked_add(mask).map(|v| v & !mask) else {
            return Ok((current, None));
        };
        let Some(new_page_end) = new_brk.checked_add(mask).map(|v| v & !mask) else {
            return Ok((current, None));
        };

        if new_page_end > old_page_end {
            let delta = new_page_end.saturating_sub(old_page_end);
            let Some(page_count) = NonZeroUsize::new(delta / PAGE_SIZE) else {
                return Ok((current, None));
            };
            let start_page = Page::containing_address(VirtualAddress::new(old_page_end));
            let flags = MapFlags::MAP_PRIVATE
                | MapFlags::MAP_FIXED_NOREPLACE
                | MapFlags::PROT_READ
                | MapFlags::PROT_WRITE;
            let mapped = guard.mmap(
                self,
                Some(start_page),
                page_count,
                flags,
                None,
                |dst_page, pf, mapper, flusher| {
                    Grant::zeroed(
                        PageSpan::new(dst_page, page_count.get()),
                        pf,
                        mapper,
                        flusher,
                        false,
                    )
                    .map_err(|_| Error::new(ENOMEM))
                },
            );
            if mapped.is_err() {
                return Ok((current, None));
            }
            guard.linux_brk_current = new_brk;
            Ok((new_brk, None))
        } else if new_page_end < old_page_end {
            let delta = old_page_end.saturating_sub(new_page_end);
            let Some(span) = PageSpan::validate_nonempty(VirtualAddress::new(new_page_end), delta)
            else {
                return Ok((current, None));
            };
            // Preflight every intersecting grant with the exact pin/extract
            // checks used by `munmap_inner` so a pinned mapping inside the
            // shrink range never leaves earlier pages partially removed.
            for (_base, info) in guard.grants.conflicts(span) {
                if info.is_pinned() || !info.can_extract(false) {
                    return Ok((current, None));
                }
            }
            let mut flusher = Flusher::with_cpu_set(&self.used_by);
            let unmapped = AddrSpace::munmap_inner(
                &mut guard.grants,
                &mut guard.table.utable,
                &mut flusher,
                span,
                false,
            );
            #[cfg(iommu_enabled)]
            if unmapped.is_ok() {
                crate::scheme::iommu::release(self, span);
            }
            drop(flusher);
            let Ok(notify) = unmapped else {
                return Ok((current, None));
            };
            guard.linux_brk_current = new_brk;
            Ok((new_brk, Some(notify)))
        } else {
            guard.linux_brk_current = new_brk;
            Ok((new_brk, None))
        }
    }
    /// Ferric Oxide: replaces `span` with zeroed private anonymous memory mapped with `flags`,
    /// letting pinned pages go, all under one hold of the address space lock, so no thread of
    /// the process ever finds the range unmapped. A registered-buffer revoke uses it on a
    /// holder's mapping (`scheme/regbuf.rs`): the holder may still be using the range, and must
    /// read zeros there rather than fault.
    ///
    /// # Errors
    ///
    /// What unmapping the span returns; the span is then left as it was.
    #[cfg(feature = "regbuf")]
    pub fn replace_with_zeroed(
        &self,
        span: PageSpan,
        flags: MapFlags,
        token: &mut CleanLockToken,
    ) -> Result<UnmapVec> {
        let mut guard = self.acquire_write(token.downgrade());
        let guard = &mut *guard;

        let mut flusher = Flusher::with_cpu_set(&self.used_by);
        let unmapped = AddrSpace::munmap_inner(
            &mut guard.grants,
            &mut guard.table.utable,
            &mut flusher,
            span,
            true,
        );
        trace_replace(&guard.table.utable, span, &unmapped);
        let notify = unmapped?;
        #[cfg(iommu_enabled)]
        crate::scheme::iommu::release(self, span);
        // Lazily backed by the shared zero frame, so this does not fail for want of memory.
        let zeroed = Grant::zeroed(
            span,
            page_flags(flags),
            &mut guard.table.utable,
            &mut flusher,
            false,
        );
        // Ferric Oxide: the journal records the zeroed grant as the fixed private map it is.
        crate::trace::trace_event!(
            ferric_trace::kernel::MM_MAP,
            guard.table.utable.table().phys().data(),
            span.base.start_address().data(),
            span.count,
            (flags | MapFlags::MAP_FIXED | MapFlags::MAP_PRIVATE).bits(),
            Error::mux(
                zeroed
                    .as_ref()
                    .map(|_| span.base.start_address().data())
                    .map_err(|_| Error::from(Enomem))
            ),
        );
        guard.grants.insert(zeroed?);
        Ok(notify)
    }
    /// Moves the grants of `src_span` (in `src_opt`'s address space, or this one) to this
    /// address space, at `requested_dst_base` as `new_flags` asks or anywhere free, resized to
    /// `new_page_count` pages. Optional `mm.move` tracing records the result before releasing
    /// the destination's lock; a fixed destination first records its `mm.replace`.
    ///
    /// # Errors
    /// Returns `EEXIST` for a conflicting `MAP_FIXED_NOREPLACE`, `ENOMEM` when no free span is
    /// found, `EBUSY` for a pinned source grant or overlapping spans, `EPERM` for permissions a
    /// source grant cannot have, or an error from unmapping or mapping. Earlier changes can
    /// remain on failure.
    pub fn r#move(
        &self,
        src_opt: Option<(&AddrSpaceWrapper, &mut AddrSpace)>,
        src_span: PageSpan,
        requested_dst_base: Option<Page>,
        new_page_count: usize,
        new_flags: MapFlags,
        notify_files_out: Option<&mut UnmapVec>,
        token: LockToken<L5>,
    ) -> Result<Page> {
        let dst_lock = self;
        // SAFETY: This is moving data between two AddrSpace. Caller ensures the two is a different AddrSpace
        let mut dst = unsafe { dst_lock.acquire_rewrite(token) };
        let dst = &mut *dst;
        #[cfg(feature = "trace")]
        let src_space = src_opt
            .as_ref()
            .map(|(_, src)| src.table.utable.table().phys().data());

        let result = Self::move_inner(
            dst_lock,
            dst,
            src_opt,
            src_span,
            requested_dst_base,
            new_page_count,
            new_flags,
            notify_files_out,
        );
        crate::trace::trace_event!(
            ferric_trace::kernel::MM_MOVE,
            src_space.unwrap_or_else(|| dst.table.utable.table().phys().data()),
            dst.table.utable.table().phys().data(),
            src_span.base.start_address().data(),
            src_span.count,
            requested_dst_base.map_or(0, |page| page.start_address().data()),
            new_page_count,
            new_flags.bits(),
            Error::mux(
                result
                    .as_ref()
                    .map(|page| page.start_address().data())
                    .map_err(|err| *err)
            ),
        );
        result
    }
    /// The body of `r#move`, with the destination locked.
    #[expect(clippy::too_many_arguments, reason = "the arguments of r#move")]
    fn move_inner(
        dst_lock: &AddrSpaceWrapper,
        dst: &mut AddrSpace,
        src_opt: Option<(&AddrSpaceWrapper, &mut AddrSpace)>,
        src_span: PageSpan,
        requested_dst_base: Option<Page>,
        new_page_count: usize,
        new_flags: MapFlags,
        mut notify_files_out: Option<&mut UnmapVec>,
    ) -> Result<Page> {
        // Ferric Oxide: the moved memory leaves its DMA mappings behind (scheme/iommu.rs).
        #[cfg(iommu_enabled)]
        let src_owner: &AddrSpaceWrapper = src_opt.as_ref().map_or(dst_lock, |(aw, _)| *aw);

        let mut src_flusher;
        let mut src_opt = match src_opt {
            Some((aw, a)) => {
                src_flusher = Flusher::with_cpu_set(&aw.used_by);
                Some((&mut a.grants, &mut a.table.utable, &mut src_flusher))
            }
            None => None,
        };
        let mut dst_flusher = Flusher::with_cpu_set(&dst_lock.used_by);

        // Ferric Oxide: `r#move` inserts a grant without going through `mmap`, so it needs the
        // same user-space range rule (`grant_span_size`).
        grant_span_size(new_page_count, requested_dst_base, new_flags)?;

        let dst_base = match requested_dst_base {
            Some(base) if new_flags.contains(MapFlags::MAP_FIXED_NOREPLACE) => {
                if dst
                    .grants
                    .conflicts(PageSpan::new(base, new_page_count))
                    .next()
                    .is_some()
                {
                    return Err(Error::new(EEXIST));
                }

                base
            }
            Some(base) if new_flags.contains(MapFlags::MAP_FIXED) => {
                let unpin = false;
                let unmapped = AddrSpace::munmap_inner(
                    &mut dst.grants,
                    &mut dst.table.utable,
                    &mut dst_flusher,
                    PageSpan::new(base, new_page_count),
                    unpin,
                );
                trace_replace(
                    &dst.table.utable,
                    PageSpan::new(base, new_page_count),
                    &unmapped,
                );
                // Ferric Oxide: see `munmap`. Released before the error is returned, since
                // the grants removed before an error are gone too.
                #[cfg(iommu_enabled)]
                crate::scheme::iommu::release(dst_lock, PageSpan::new(base, new_page_count));
                let notify_files = unmapped?;
                if let Some(notify_files_out) = notify_files_out.as_mut() {
                    notify_files_out.extend(notify_files);
                }

                base
            }
            _ => {
                dst.grants
                    .find_free(dst.mmap_min, cmp::max(new_page_count, src_span.count))
                    .ok_or(Error::new(ENOMEM))?
                    .base
            }
        };

        let (src_grants, src_mapper, src_flusher) = match &mut src_opt {
            Some((g, m, f)) => (&mut **g, &mut **m, &mut **f),
            None => (&mut dst.grants, &mut dst.table.utable, &mut dst_flusher),
        };

        if src_grants
            .conflicts(src_span)
            .any(|(_, g)| !g.can_extract(false))
        {
            return Err(Error::new(EBUSY));
        }
        if src_grants
            .conflicts(src_span)
            .any(|(_, g)| !g.can_have_flags(new_flags))
        {
            return Err(Error::new(EPERM));
        }
        if PageSpan::new(dst_base, new_page_count).intersects(src_span) {
            return Err(Error::new(EBUSY));
        }
        // Ferric Oxide: the source's DMA mappings are released only for memory that has left
        // it (`ferric_iommu::dma::moved`), so a move that fails part way keeps the device
        // reach of what stayed. The destination span is never released here.
        #[cfg(iommu_enabled)]
        let released = |left: PageSpan| crate::scheme::iommu::release(src_owner, left);
        #[cfg(not(iommu_enabled))]
        let released = |_: PageSpan| ();

        if new_page_count < src_span.count {
            let unpin = false;
            let shrunk = PageSpan::new(
                src_span.base.next_by(new_page_count),
                src_span.count - new_page_count,
            );
            let unmapped =
                AddrSpace::munmap_inner(src_grants, src_mapper, src_flusher, shrunk, unpin);
            // As in `munmap`: whatever was removed before an error has left as well.
            released(shrunk);
            let notify_files = unmapped?;
            if let Some(notify_files_out) = notify_files_out.as_mut() {
                notify_files_out.extend(notify_files);
            }
        }

        let mut remaining_src_span =
            PageSpan::new(src_span.base, cmp::min(src_span.count, new_page_count));

        let to_remap = src_grants
            .conflicts(remaining_src_span)
            .map(|(b, _)| b)
            .collect::<Vec<_>>();

        let mut prev_grant_end = src_span.base;

        ferric_iommu::dma::moved::move_pieces(
            to_remap,
            |grant_base| {
                if prev_grant_end < grant_base {
                    let hole_page_count = grant_base.offset_from(prev_grant_end);
                    let hole_span = PageSpan::new(
                        dst_base.next_by(prev_grant_end.offset_from(src_span.base)),
                        hole_page_count,
                    );
                    dst.grants.insert(Grant::zeroed(
                        hole_span,
                        page_flags(new_flags),
                        &mut dst.table.utable,
                        &mut dst_flusher,
                        false,
                    )?);
                }

                let src_grants = src_opt
                    .as_mut()
                    .map_or(&mut dst.grants, |(g, _, _)| &mut *g);
                let grant = src_grants
                    .remove_containing(grant_base)
                    .expect("grant cannot disappear");
                let grant_span = PageSpan::new(grant.base, grant.info.page_count());
                let (before, middle, after) = grant
                    .extract(remaining_src_span.intersection(grant_span))
                    .expect("called intersect(), must succeed");

                if let Some(before) = before {
                    src_grants.insert(before);
                }
                if let Some(after) = after {
                    src_grants.insert(after);
                }

                let dst_grant_base = dst_base.next_by(middle.base.offset_from(src_span.base));
                let middle_span = middle.span();

                let mut middle = middle;
                let moved = match src_opt.as_mut() {
                    Some((_, other_mapper, other_flusher)) => middle.transfer(
                        dst_grant_base,
                        page_flags(new_flags),
                        other_mapper,
                        Some(&mut dst.table.utable),
                        other_flusher,
                        &mut dst_flusher,
                    ),
                    None => middle.transfer(
                        dst_grant_base,
                        page_flags(new_flags),
                        &mut dst.table.utable,
                        None,
                        &mut dst_flusher,
                        &mut NopFlusher,
                    ),
                };
                if let Err(err) = moved {
                    // `transfer` left the pages mapped in the source: give the grant back to it.
                    src_opt
                        .as_mut()
                        .map_or(&mut dst.grants, |(g, _, _)| &mut *g)
                        .insert(middle);
                    return Err(err);
                }
                dst.grants.insert(middle);

                prev_grant_end = middle_span.base.next_by(middle_span.count);
                let pages_advanced = prev_grant_end.offset_from(remaining_src_span.base);
                remaining_src_span =
                    PageSpan::new(prev_grant_end, remaining_src_span.count - pages_advanced);
                Ok(middle_span)
            },
            released,
        )?;

        if prev_grant_end < src_span.base.next_by(new_page_count) {
            let last_hole_span = PageSpan::new(
                dst_base.next_by(prev_grant_end.offset_from(src_span.base)),
                new_page_count - prev_grant_end.offset_from(src_span.base),
            );
            dst.grants.insert(Grant::zeroed(
                last_hole_span,
                page_flags(new_flags),
                &mut dst.table.utable,
                &mut dst_flusher,
                false,
            )?);
        }

        Ok(dst_base)
    }
    /// Borrows a page from user memory, requiring that the frame be Allocated and read/write. This
    /// is intended to be used for user-kernel shared memory.
    pub fn borrow_frame_enforce_rw_allocated(
        self: &Arc<Self>,
        page: Page,
        token: &mut CleanLockToken,
    ) -> Result<RaiiFrame> {
        // Ferric Oxide: the body is `borrow_frame_enforce_rw_with`, shared with
        // `borrow_frame_enforce_rw_anonymous`.
        self.borrow_frame_enforce_rw_with(
            page,
            |provider| matches!(provider, Provider::Allocated { .. }),
            token,
        )
    }
    /// Ferric Oxide: borrows a read/write page of anonymous user memory, private or
    /// `MAP_SHARED`, as `borrow_frame_enforce_rw_allocated` does, but refusing private mappings
    /// of a file, physically contiguous allocations and pages the process only borrows from
    /// another (pinned borrows, context/reshare.rs): regbuf registration, which must pin plain
    /// anonymous memory of the caller's own.
    ///
    /// # Errors
    ///
    /// `EINVAL` when the page is not mapped, `EPERM` when it is not read/write anonymous
    /// memory of the caller's own, `ENOMEM` when memory runs out.
    #[cfg(feature = "regbuf")]
    pub fn borrow_frame_enforce_rw_anonymous(
        self: &Arc<Self>,
        page: Page,
        token: &mut CleanLockToken,
    ) -> Result<RaiiFrame> {
        self.borrow_frame_enforce_rw_with(
            page,
            |provider| {
                matches!(
                    provider,
                    Provider::Allocated {
                        cow_file_ref: None,
                        cow_lease: None,
                        phys_contiguous: false,
                    } | Provider::AllocatedShared {
                        is_pinned_userscheme_borrow: false,
                    }
                )
            },
            token,
        )
    }
    /// Ferric Oxide: borrows a read/write page whose grant provider `accepts`
    /// (`borrow_frame_enforce_rw_allocated` and `borrow_frame_enforce_rw_anonymous`).
    fn borrow_frame_enforce_rw_with(
        self: &Arc<Self>,
        page: Page,
        accepts: impl FnOnce(&Provider) -> bool,
        token: &mut CleanLockToken,
    ) -> Result<RaiiFrame> {
        let mut lock_token = token.token();
        let guard = self.acquire_write(lock_token.downgrade());

        let (_start_page, info) = guard.grants.contains(page).ok_or(Error::new(EINVAL))?;

        if !info.can_have_flags(MapFlags::PROT_READ | MapFlags::PROT_WRITE) {
            return Err(Error::new(EPERM));
        }
        if !accepts(&info.provider) {
            return Err(Error::new(EPERM));
        }

        let mut guard_lock = None;
        let frame = if let Some((f, fl)) = guard.table.utable.translate(page.start_address())
            && fl.has_write()
        {
            Frame::containing(f)
        } else {
            let (frame, flush, new_guard) = correct_inner(self, guard, page, AccessMode::Write, 0)
                .map_err(|_| Error::new(ENOMEM))?;
            crate::tlb_stats::flush_page(flush);
            guard_lock = Some(new_guard);

            frame
        };

        let frame = match get_page_info(frame)
            .expect("missing page info for Allocated or AllocatedShared grant")
            .add_ref(RefKind::Shared)
        {
            Ok(_) => Ok(unsafe { RaiiFrame::new_unchecked(frame) }),
            Err(AddRefError::RcOverflow) => Err(Error::new(ENOMEM)),
            Err(AddRefError::SharedToCow) => unreachable!(),
            Err(AddRefError::CowToShared) => unreachable!(
                "if it was CoW, it was read-only, but in that case we already called correct_inner"
            ),
        };
        drop(guard_lock);

        frame
    }
}
impl AddrSpace {
    pub fn current() -> Result<Arc<AddrSpaceWrapper>> {
        PercpuBlock::current()
            .current_addrsp
            .borrow()
            .clone()
            .ok_or(Error::new(ESRCH))
    }

    pub fn new() -> Result<Self> {
        // Ferric Oxide: with KPTI, the table is a pair with a shadow loaded in user space.
        #[cfg(target_arch = "x86_64")]
        let kpti = crate::arch::kpti::enabled();
        #[cfg(target_arch = "x86_64")]
        let paired = kpti.then(crate::arch::kpti::new_user_table);
        #[cfg(not(target_arch = "x86_64"))]
        let paired: Option<Option<PageMapper>> = None;
        let utable = match paired {
            Some(utable) => utable.ok_or(Error::new(ENOMEM))?,
            None => unsafe {
                PageMapper::create(
                    TableKind::User,
                    crate::memory::TheFrameAllocator(NumaMemoryPolicy::NodeLocalLeniant),
                )
                .ok_or(Error::new(ENOMEM))?
            },
        };

        Ok(Self {
            grants: UserGrants::new(),
            table: Table {
                utable,
                #[cfg(target_arch = "x86_64")]
                kpti,
            },
            mmap_min: MMAP_MIN_DEFAULT,
            #[cfg(feature = "sys_proc")]
            images: Vec::new(),
            #[cfg(feature = "linux_abi")]
            linux_brk_base: 0,
            #[cfg(feature = "linux_abi")]
            linux_brk_current: 0,
        })
    }
    fn munmap_inner(
        this_grants: &mut UserGrants,
        this_mapper: &mut PageMapper,
        this_flusher: &mut Flusher,
        mut requested_span: PageSpan,
        unpin: bool,
    ) -> Result<UnmapVec> {
        let mut notify_files = UnmapVec::new();

        let next = |grants: &mut UserGrants, span: PageSpan| {
            grants
                .conflicts(span)
                .map(|(base, info)| {
                    if info.is_pinned() && !unpin {
                        Err(Error::new(EBUSY))
                    } else if !info.can_extract(unpin) {
                        Err(Error::new(EINVAL))
                    } else {
                        Ok(PageSpan::new(base, info.page_count))
                    }
                })
                .next()
        };

        while let Some(conflicting_span_res) = next(this_grants, requested_span) {
            let conflicting_span = conflicting_span_res?;

            let mut grant = this_grants
                .remove_containing(conflicting_span.base)
                .expect("conflicting region didn't exist");
            if unpin {
                grant.info.unpin();
            }

            let intersection = conflicting_span.intersection(requested_span);

            requested_span = {
                // In the following diagrams [---> indicates a range of
                // base..base+count where the [ is at the base and > is at
                // base+count. In other words, the [ is part of the range and
                // the > is not part of the range.
                if conflicting_span.end() < requested_span.end() {
                    // [------>     conflicting_span
                    //    [-------> requested_span
                    //        [---> next requested_span
                    // or
                    //    [---->    conflicting_span
                    // [----------> requested_span
                    //         [--> next requested_span
                    PageSpan::new(
                        conflicting_span.end(),
                        requested_span.end().offset_from(conflicting_span.end()),
                    )
                } else {
                    // [----------> conflicting_span
                    //    [----->   requested_span
                    //              next requested_span
                    // or
                    //   [--------> conflicting_span
                    // [-------->   requested_span
                    //              next requested_span
                    PageSpan::empty()
                }
            };

            let (before, grant, after) = grant
                .extract(intersection)
                .expect("conflicting region shared no common parts");

            // Keep untouched regions
            if let Some(before) = before {
                this_grants.insert(before);
            }
            if let Some(after) = after {
                this_grants.insert(after);
            }

            // Remove irrelevant region
            // TODO: Lock ordering violation
            let mut token = unsafe { CleanLockToken::new() };
            let unmap_result = grant.unmap(this_mapper, this_flusher, &mut token);

            // Notify scheme that holds grant
            if unmap_result.file_desc.is_some() {
                notify_files.push(unmap_result);
            }
        }

        Ok(notify_files)
    }
    pub fn mmap_anywhere(
        &mut self,
        dst_lock: &AddrSpaceWrapper,
        page_count: NonZeroUsize,
        flags: MapFlags,
        map: impl FnOnce(Page, PageFlags<RmmA>, &mut PageMapper, &mut Flusher) -> Result<Grant>,
    ) -> Result<Page> {
        self.mmap(dst_lock, None, page_count, flags, None, map)
    }
    /// Selects a span, builds its grant with `map`, and inserts it into this address space.
    /// Optional `mm.map` tracing records the request and result under the write lock.
    ///
    /// # Errors
    /// Returns `EINVAL` when the span is outside user space (in `[0, USER_END_OFFSET)`) or a
    /// fixed base would put its end there, `EEXIST` for a conflicting `MAP_FIXED_NOREPLACE`,
    /// `ENOMEM` when the span does not fit in user space or no free span is found, or an error
    /// from unmapping/rebuilding a fixed span or from `map`.
    /// Fixed replacement may already have removed old grants when `map` fails.
    ///
    /// # Panics
    /// Panics if `dst_lock` is not the wrapper owning this address space.
    pub fn mmap(
        &mut self,
        dst_lock: &AddrSpaceWrapper,
        requested_base_opt: Option<Page>,
        page_count: NonZeroUsize,
        flags: MapFlags,
        notify_files_out: Option<&mut UnmapVec>,
        map: impl FnOnce(Page, PageFlags<RmmA>, &mut PageMapper, &mut Flusher) -> Result<Grant>,
    ) -> Result<Page> {
        assert_eq!(dst_lock.inner.as_mut_ptr(), self as *mut Self);

        // Ferric Oxide: refuse a span that leaves user space before touching the grant table
        // (`grant_span_size`, which `r#move` also uses). It runs inside the traced region so
        // `mm.map` records a rejected span like any other failed mapping.
        let result = (|| {
            grant_span_size(page_count.get(), requested_base_opt, flags)?;

            let selected_span = match requested_base_opt {
                // TODO: Rename MAP_FIXED+MAP_FIXED_NOREPLACE to MAP_FIXED and
                // MAP_FIXED_REPLACE/MAP_REPLACE?
                Some(requested_base) => {
                    let requested_span = PageSpan::new(requested_base, page_count.get());

                    if flags.contains(MapFlags::MAP_FIXED_NOREPLACE) {
                        if self.grants.conflicts(requested_span).next().is_some() {
                            return Err(Error::new(EEXIST));
                        }
                        requested_span
                    } else if flags.contains(MapFlags::MAP_FIXED) {
                        let unpin = false;
                        let unmapped = Self::munmap_inner(
                            &mut self.grants,
                            &mut self.table.utable,
                            &mut Flusher::with_cpu_set(&dst_lock.used_by),
                            requested_span,
                            unpin,
                        );
                        trace_replace(&self.table.utable, requested_span, &unmapped);
                        let mut notify_files = unmapped?;
                        // Ferric Oxide: see `AddrSpaceWrapper::munmap`.
                        #[cfg(iommu_enabled)]
                        crate::scheme::iommu::release(dst_lock, requested_span);
                        if let Some(notify_files_out) = notify_files_out {
                            notify_files_out.append(&mut notify_files);
                        }

                        requested_span
                    } else {
                        self.grants
                            .find_free_near(self.mmap_min, page_count.get(), Some(requested_base))
                            .ok_or(Error::new(ENOMEM))?
                    }
                }
                None => self
                    .grants
                    .find_free(self.mmap_min, page_count.get())
                    .ok_or(Error::new(ENOMEM))?,
            };

            // TODO: Threads share address spaces, so not only the inactive flusher should be sending
            // out IPIs. IPIs will only be sent when downgrading mappings (i.e. when a stale TLB entry
            // will not be corrected by a page fault), and will furthermore require proper
            // synchronization.

            let grant = map(
                selected_span.base,
                page_flags(flags),
                &mut self.table.utable,
                &mut Flusher::with_cpu_set(&dst_lock.used_by),
            )?;
            self.grants.insert(grant);

            Ok(selected_span.base)
        })();
        crate::trace::trace_event!(
            ferric_trace::kernel::MM_MAP,
            self.table.utable.table().phys().data(),
            requested_base_opt.map_or(0, |page| page.start_address().data()),
            page_count.get(),
            flags.bits(),
            Error::mux(result.map(|page| page.start_address().data())),
        );
        result
    }

    pub fn into_drop(self, token: &mut CleanLockToken) {
        let mut this = ManuallyDrop::new(self);
        this.inner_drop(token);
        unsafe {
            core::ptr::drop_in_place(&mut this.grants);
            core::ptr::drop_in_place(&mut this.table);
        }
    }

    fn inner_drop(&mut self, token: &mut CleanLockToken) {
        crate::trace::trace_event!(
            ferric_trace::kernel::MM_DESTROY,
            self.table.utable.table().phys().data(),
            grant_totals(&self.grants).0,
            grant_totals(&self.grants).1,
        );
        for mut grant in core::mem::take(&mut self.grants).into_iter() {
            // Unpinning the grant is allowed, because pinning only occurs in UserScheme calls to
            // prevent unmapping the mapped range twice (which would corrupt only the scheme
            // provider), but it won't be able to double free any range after this address space
            // has been dropped!
            grant.info.unpin();

            // TODO: Optimize away clearing the actual page tables? Since this address space is no
            // longer arc-rwlock wrapped, it cannot be referenced `External`ly by borrowing grants,
            // so it should suffice to iterate over PageInfos and decrement and maybe deallocate
            // the underlying pages (and send some funmaps).
            let res = { grant.unmap(&mut self.table.utable, &mut NopFlusher, token) };

            let _ = res.unmap(token);
        }
    }
}

pub struct AddrSpaceSwitchReadGuard {
    pub lock: RwLockReadGuard<'static, L5, AddrSpace>,
}

impl AddrSpaceSwitchReadGuard {
    /// # Safety
    ///
    /// Erases the lifetime so unsafe for obvious reasons.
    pub unsafe fn new(guard: RwLockReadGuard<'_, L5, AddrSpace>) -> Self {
        Self {
            // extend lifetime
            lock: unsafe {
                core::mem::transmute::<RwLockReadGuard<'_, _, _>, RwLockReadGuard<'_, _, _>>(guard)
            },
        }
    }
}
impl Deref for AddrSpaceSwitchReadGuard {
    type Target = RwLockReadGuard<'static, L5, AddrSpace>;

    fn deref(&self) -> &Self::Target {
        &self.lock
    }
}

#[derive(Debug)]
pub struct UserGrants {
    // Using a BTreeMap for its range method.
    inner: BTreeMap<Page, GrantInfo>,
    // Holes ordered by memory address for merging adjacent holes
    holes_by_addr: BTreeMap<VirtualAddress, usize>,
    // Holes ordered by size then start address for fast allocations
    holes_by_size: BTreeSet<(usize, VirtualAddress)>,
    // Ferric Oxide (ASLR): where mmaps without an address start looking, chosen at random for
    // each address space. Zero keeps upstream's lowest-fit placement.
    aslr_base: usize,
}

#[derive(Clone, Copy)]
pub struct PageSpan {
    pub base: Page,
    pub count: usize,
}
impl PageSpan {
    pub fn new(base: Page, count: usize) -> Self {
        Self { base, count }
    }
    pub fn empty() -> Self {
        Self {
            base: Page::containing_address(VirtualAddress::new(0)),
            count: 0,
        }
    }
    pub fn validate_nonempty(address: VirtualAddress, size: usize) -> Option<Self> {
        Self::validate(address, size).filter(|this| !this.is_empty())
    }
    pub fn validate(address: VirtualAddress, size: usize) -> Option<Self> {
        if !address.data().is_multiple_of(PAGE_SIZE) || !size.is_multiple_of(PAGE_SIZE) {
            return None;
        }
        if address.data().saturating_add(size) > crate::USER_END_OFFSET {
            return None;
        }

        Some(Self::new(
            Page::containing_address(address),
            size / PAGE_SIZE,
        ))
    }
    pub fn is_empty(&self) -> bool {
        self.count == 0
    }
    pub fn intersection(&self, with: PageSpan) -> PageSpan {
        Self::between(
            cmp::max(self.base, with.base),
            cmp::min(self.end(), with.end()),
        )
    }
    pub fn intersects(&self, with: PageSpan) -> bool {
        !self.intersection(with).is_empty()
    }
    pub fn slice(&self, inner_span: PageSpan) -> (Option<PageSpan>, PageSpan, Option<PageSpan>) {
        (self.before(inner_span), inner_span, self.after(inner_span))
    }
    pub fn pages(self) -> impl Iterator<Item = Page> {
        (0..self.count).map(move |i| self.base.next_by(i))
    }

    pub fn end(&self) -> Page {
        self.base.next_by(self.count)
    }

    /// Returns the span from the start of self until the start of the specified span.
    pub fn before(self, span: Self) -> Option<Self> {
        assert!(self.base <= span.base);
        Some(Self::between(self.base, span.base)).filter(|reg| !reg.is_empty())
    }

    /// Returns the span from the end of the given span until the end of self.
    pub fn after(self, span: Self) -> Option<Self> {
        assert!(span.end() <= self.end());
        Some(Self::between(span.end(), self.end())).filter(|reg| !reg.is_empty())
    }
    /// Returns the span between two pages, `[start, end)`, truncating to zero if end < start.
    pub fn between(start: Page, end: Page) -> Self {
        Self::new(
            start,
            end.start_address()
                .data()
                .saturating_sub(start.start_address().data())
                / PAGE_SIZE,
        )
    }
}

impl Default for UserGrants {
    fn default() -> Self {
        Self::new()
    }
}
impl Debug for PageSpan {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(
            f,
            "[{:p}:{:p}, {} pages]",
            self.base.start_address().data() as *const u8,
            self.base
                .start_address()
                .add(self.count * PAGE_SIZE - 1)
                .data() as *const u8,
            self.count
        )
    }
}

/// Lowest address the random mmap base can take.
#[cfg(feature = "aslr")]
const ASLR_BASE_MIN: usize = 1 << 32;
/// Size of the range the random mmap base is drawn from: 16 TiB, 32 bits of page-granular
/// randomness, leaving most of the 128 TiB user half for the mappings themselves.
#[cfg(feature = "aslr")]
const ASLR_BASE_RANGE: usize = 1 << 44;

/// Ferric Oxide (ASLR): a random, page-aligned start for the mmap search of a new address space,
/// or 0 (upstream placement) without the `aslr` feature or hardware randomness.
fn aslr_base() -> usize {
    #[cfg(feature = "aslr")]
    if let Some(random) = ferric_hwrand::u64().and_then(|r| usize::try_from(r).ok()) {
        let offset = (random % ASLR_BASE_RANGE) & !(PAGE_SIZE - 1);
        return ASLR_BASE_MIN.saturating_add(offset);
    }
    0
}

impl UserGrants {
    pub fn new() -> Self {
        let mut holes_by_addr = BTreeMap::new();
        let mut holes_by_size = BTreeSet::new();

        let initial_offset = VirtualAddress::new(0);
        let initial_size = crate::USER_END_OFFSET;

        holes_by_addr.insert(initial_offset, initial_size);
        holes_by_size.insert((initial_size, initial_offset));

        Self {
            inner: BTreeMap::new(),
            holes_by_addr,
            holes_by_size,
            aslr_base: aslr_base(),
        }
    }
    /// Internal helper to keep the two hole maps in sync
    fn insert_hole(&mut self, offset: VirtualAddress, size: usize) {
        // The same offset can be re-inserted with a different size when adjacent holes are merged,
        // and leaving the old `(size, offset)` behind in the size index would let `find_free` pick
        // a hole that no longer reaches that far.
        if let Some(previous_size) = self.holes_by_addr.insert(offset, size) {
            self.holes_by_size.remove(&(previous_size, offset));
        }
        self.holes_by_size.insert((size, offset));
    }
    /// Internal helper to keep the two hole maps in sync
    fn remove_hole(&mut self, offset: &VirtualAddress) -> Option<usize> {
        if let Some(size) = self.holes_by_addr.remove(offset) {
            self.holes_by_size.remove(&(size, *offset));
            Some(size)
        } else {
            None
        }
    }
    /// Internal helper to keep the two hole maps in sync
    fn resize_hole(&mut self, offset: &VirtualAddress, new_size: usize) {
        if let Some(size) = self.holes_by_addr.get_mut(offset) {
            self.holes_by_size.remove(&(*size, *offset));
            *size = new_size;
            self.holes_by_size.insert((new_size, *offset));
        }
    }

    /// Returns the grant, if any, which occupies the specified page
    pub fn contains(&self, page: Page) -> Option<(Page, &GrantInfo)> {
        self.inner
            .range(..=page)
            .next_back()
            .filter(|(base, info)| (**base..base.next_by(info.page_count)).contains(&page))
            .map(|(base, info)| (*base, info))
    }

    /// Returns an iterator over all grants that occupy some part of the
    /// requested region
    pub fn conflicts(&self, span: PageSpan) -> impl Iterator<Item = (Page, &'_ GrantInfo)> + '_ {
        let start = self.contains(span.base);

        // If there is a grant that contains the base page, start searching at the base of that
        // grant, rather than the requested base here.
        let start_span = start
            .map(|(base, info)| PageSpan::new(base, info.page_count))
            .unwrap_or(span);

        self.inner
            .range(start_span.base..)
            .take_while(move |(base, info)| PageSpan::new(**base, info.page_count).intersects(span))
            .map(|(base, info)| (*base, info))
    }
    // TODO: DEDUPLICATE CODE!
    pub fn conflicts_mut(
        &mut self,
        span: PageSpan,
    ) -> impl Iterator<Item = (Page, &'_ mut GrantInfo)> + '_ {
        let start = self.contains(span.base);

        // If there is a grant that contains the base page, start searching at the base of that
        // grant, rather than the requested base here.
        let start_span = start
            .map(|(base, info)| PageSpan::new(base, info.page_count))
            .unwrap_or(span);

        self.inner
            .range_mut(start_span.base..)
            .take_while(move |(base, info)| PageSpan::new(**base, info.page_count).intersects(span))
            .map(|(base, info)| (*base, info))
    }
    /// Return a free region with the specified size
    // TODO: Alignment (x86_64: 4 KiB, 2 MiB, or 1 GiB).
    // TODO: Support finding grant close to a requested address?
    pub fn find_free_near(
        &self,
        min: usize,
        page_count: usize,
        _near: Option<Page>,
    ) -> Option<PageSpan> {
        // Get first available hole, but do reserve the page starting from zero as most compiled
        // languages cannot handle null pointers safely even if they point to valid memory. If an
        // application absolutely needs to map the 0th page, they will have to do so explicitly via
        // MAP_FIXED/MAP_FIXED_NOREPLACE.
        // TODO: Allow explicitly allocating guard pages? Perhaps using mprotect or mmap with
        // PROT_NONE?

        // `mmap` rejects spans that do not fit in user space, and the saturating arithmetic keeps
        // an oversized `min` or hole from wrapping into a bogus fit.
        let req_size = page_count.checked_mul(PAGE_SIZE)?;
        let (_, hole_start) = self
            .holes_by_size
            .range((req_size, VirtualAddress::new(0))..)
            .find(|&&(hole_size, hole_offset)| {
                // A hole might be large enough, but the usable
                // portion above `min` address might be too small.
                let usable_start = cmp::max(hole_offset.data(), min);
                let hole_end = hole_offset.data().saturating_add(hole_size);
                usable_start.saturating_add(req_size) <= hole_end
            })?;
        // Create new region
        Some(PageSpan::new(
            Page::containing_address(VirtualAddress::new(cmp::max(hole_start.data(), min))),
            page_count,
        ))
    }
    pub fn find_free(&self, min: usize, page_count: usize) -> Option<PageSpan> {
        // Ferric Oxide (ASLR): prefer the random base, and fall back to the whole space when
        // nothing above it fits.
        if self.aslr_base > min
            && let Some(span) = self.find_free_near(self.aslr_base, page_count, None)
        {
            return Some(span);
        }
        self.find_free_near(min, page_count, None)
    }
    fn reserve(&mut self, base: Page, page_count: usize) {
        let start_address = base.start_address();
        // `mmap` keeps every span inside user space, so none of this can overflow. It saturates
        // anyway: a wrapped end would split the free space in the wrong place, and a wrapped
        // remainder would insert a hole over grants that are already there.
        let size = page_count.saturating_mul(PAGE_SIZE);
        let end_address = VirtualAddress::new(start_address.data().saturating_add(size));

        let previous_hole = self
            .holes_by_addr
            .range(..start_address)
            .next_back()
            .map(|(&k, &v)| (k, v));

        if let Some((hole_offset, hole_size)) = previous_hole {
            let prev_hole_end = hole_offset.data().saturating_add(hole_size);

            // Note that prev_hole_end cannot exactly equal start_address, since that would imply
            // there is another grant at that position already, as it would otherwise have been
            // larger.

            if prev_hole_end > start_address.data() {
                // hole_offset must be below (but never equal to) the start address due to the
                // `..start_address()` limit; hence, all we have to do is to shrink the
                // previous offset.
                self.resize_hole(&hole_offset, start_address.data() - hole_offset.data());
            }
            if prev_hole_end > end_address.data() {
                // The grant is splitting this hole in two, so insert the new one at the end.
                self.insert_hole(end_address, prev_hole_end - end_address.data());
            }
        }

        // Next hole
        if let Some(hole_size) = self.remove_hole(&start_address)
            && let Some(remainder) = hole_size.checked_sub(size)
            && remainder > 0
        {
            self.insert_hole(end_address, remainder);
        }
    }

    fn unreserve(&mut self, base: Page, page_count: usize) {
        let start_address = base.start_address();
        // See `reserve`; a wrapped end would drop or corrupt the hole that covers user space.
        let size = page_count.saturating_mul(PAGE_SIZE);
        let end_address = VirtualAddress::new(start_address.data().saturating_add(size));

        // The size of any possible hole directly after the to-be-freed region.
        let exactly_after_size = self.remove_hole(&end_address);
        // There was a range that began exactly prior to the to-be-freed region, so simply
        // increment the size such that it occupies the grant too. If in addition there was a grant
        // directly after the grant, include it too in the size.
        if let Some((hole_offset, _hole_size)) = self
            .holes_by_addr
            .range(..start_address)
            .next_back()
            .filter(|(offset, size)| offset.data().saturating_add(**size) == start_address.data())
            .map(|(&offset, &size)| (offset, size))
        {
            self.resize_hole(
                &hole_offset,
                end_address
                    .data()
                    .saturating_sub(hole_offset.data())
                    .saturating_add(exactly_after_size.unwrap_or(0)),
            );
        } else {
            // There was no free region directly before the to-be-freed region, however will
            // now unconditionally insert a new free region where the grant was, and add that extra
            // size if there was something after it.
            self.insert_hole(
                start_address,
                size.saturating_add(exactly_after_size.unwrap_or(0)),
            );
        }
    }
    pub fn insert(&mut self, mut grant: Grant) {
        assert!(self
            .conflicts(PageSpan::new(grant.base, grant.info.page_count))
            .next()
            .is_none());
        self.reserve(grant.base, grant.info.page_count);

        let before_region = self
            .inner
            .range(..grant.base)
            .next_back()
            .filter(|(base, info)| {
                base.next_by(info.page_count) == grant.base
                    && info.can_be_merged_if_adjacent(&grant.info)
            })
            .map(|(base, info)| (*base, info.page_count));

        let after_region = self
            .inner
            .range(grant.span().end()..)
            .next()
            .filter(|(base, info)| {
                **base == grant.base.next_by(grant.info.page_count)
                    && info.can_be_merged_if_adjacent(&grant.info)
            })
            .map(|(base, info)| (*base, info.page_count));

        if let Some((before_base, before_page_count)) = before_region {
            grant.base = before_base;
            grant.info.page_count += before_page_count;

            core::mem::forget(self.inner.remove(&before_base));
        }
        if let Some((after_base, after_page_count)) = after_region {
            grant.info.page_count += after_page_count;

            core::mem::forget(self.inner.remove(&after_base));
        }

        self.inner.insert(grant.base, grant.info);
    }

    pub fn remove_containing(&mut self, page: Page) -> Option<Grant> {
        // Points to the gap *after* the greatest grant smaller than or equal to `page`.
        let mut cursor = self.inner.upper_bound_mut(Bound::Included(&page));
        let (&base, info) = cursor.peek_prev()?;

        if (base..base.next_by(info.page_count())).contains(&page) {
            let (base, info) = cursor.remove_prev().unwrap();
            self.unreserve(base, info.page_count());
            Some(Grant { base, info })
        } else {
            None
        }
    }

    pub fn iter(&self) -> impl Iterator<Item = (Page, &GrantInfo)> + '_ {
        self.inner.iter().map(|(base, info)| (*base, info))
    }
    pub fn is_empty(&self) -> bool {
        self.inner.is_empty()
    }
    pub fn into_iter(self) -> impl Iterator<Item = Grant> {
        self.inner
            .into_iter()
            .map(|(base, info)| Grant { base, info })
    }
}

#[derive(Debug)]
pub struct GrantInfo {
    page_count: usize,
    flags: PageFlags<RmmA>,
    // TODO: Rename to unmapped?
    mapped: bool,
    pub(crate) provider: Provider,
}

/// Enumeration of various types of grants.
#[derive(Debug)]
pub enum Provider {
    /// The grant is owned, but possibly CoW-shared.
    ///
    /// The pages this grant spans, need not necessarily be initialized right away, and can be
    /// populated either from zeroed frames, the CoW zeroed frame, or from a scheme fmap call, if
    /// mapped with MAP_LAZY. All frames must have an available PageInfo.
    Allocated {
        cow_file_ref: Option<GrantFileRef>,
        cow_lease: Option<Arc<FmapLease>>,
        phys_contiguous: bool,
    },

    /// The grant is owned, but possibly shared.
    ///
    /// The pages may only be lazily initialized, if the address space has not yet been cloned (when forking).
    ///
    /// This type of grants is obtained from MAP_SHARED anonymous or `memory:` mappings, i.e.
    /// allocated memory that remains shared after address space clones.
    AllocatedShared { is_pinned_userscheme_borrow: bool },

    /// The grant is not owned, but borrowed from physical memory frames that do not belong to the
    /// frame allocator. The kernel will forbid borrowing any physical memory range, that the
    /// memory map has indicated is regular allocatable RAM.
    PhysBorrowed { base: Frame },

    /// The memory is borrowed directly from another address space.
    External {
        address_space: Arc<AddrSpaceWrapper>,
        src_base: Page,
        is_pinned_userscheme_borrow: bool,
    },

    /// The memory is MAP_SHARED borrowed from a scheme.
    ///
    /// Since the address space is not tracked here, all nonpresent pages must be present before
    /// the fmap operation completes, unless MAP_LAZY is specified. They are tracked using
    /// PageInfo, or treated as PhysBorrowed if any frame lacks a PageInfo.
    FmapBorrowed {
        file_ref: GrantFileRef,
        lease: Option<Arc<FmapLease>>,
        pin_refcount: usize,
    },
}

#[derive(Debug)]
pub struct Grant {
    pub(crate) base: Page,
    pub(crate) info: GrantInfo,
}

#[derive(Clone, Debug)]
pub struct GrantFileRef {
    pub description: Arc<LockedFileDescription>,
    pub base_offset: usize,
}

impl Grant {
    // TODO: PageCount newtype, to avoid confusion between bytes and pages?

    // `base` must be mapped by the caller.
    pub fn allocated_one_page_nomap(base: Page, flags: PageFlags<RmmA>) -> Grant {
        Grant {
            base,
            info: GrantInfo {
                page_count: 1,
                flags,
                mapped: true,
                provider: Provider::Allocated {
                    cow_file_ref: None,
                    cow_lease: None,
                    phys_contiguous: false,
                },
            },
        }
    }

    // TODO: is_pinned
    pub fn allocated_shared_one_page(
        frame: Frame,
        page: Page,
        flags: PageFlags<RmmA>,
        mapper: &mut PageMapper,
        flusher: &mut Flusher,
        is_pinned: bool,
    ) -> Result<Grant> {
        // Ferric Oxide: one page of `allocated_shared`.
        Self::allocated_shared(&[frame], page, flags, mapper, flusher, is_pinned)
    }

    /// Ferric Oxide: maps `frames` at consecutive pages from `base` as one shared grant, each
    /// frame getting a shared reference, so a multi-page mapping of borrowed frames is one
    /// grant rather than one per page (regbuf grant mappings, bounced scheme buffers).
    ///
    /// The grant covers the leading frames that could be mapped: if the page tables run out
    /// part way, it is shorter than `frames`, and the caller unmaps it and fails.
    ///
    /// # Errors
    ///
    /// `EINVAL` when `frames` is empty or a frame has no page info, `ENOMEM` when not even
    /// the first frame can be mapped or referenced.
    pub fn allocated_shared(
        frames: &[Frame],
        base: Page,
        flags: PageFlags<RmmA>,
        mapper: &mut PageMapper,
        flusher: &mut Flusher,
        is_pinned: bool,
    ) -> Result<Grant> {
        // TODO (upstream): This may not necessarily hold, as even pinned memory can remain
        // shared (e.g. proc: borrow), but it would probably be possible to forbid borrowing
        // memory there as well. Maybe make it exclusive first using cow(), unless that is too
        // expensive.
        //
        // assert_eq!(info.refcount(), RefCount::One);
        let infos = frames
            .iter()
            .map(|&frame| get_page_info(frame).map(|info| (frame, info)));
        if frames.is_empty() || infos.clone().any(|info| info.is_none()) {
            return Err(Error::new(EINVAL));
        }
        let mut mapped: usize = 0;
        for ((frame, info), page) in infos
            .flatten()
            .zip(PageSpan::new(base, frames.len()).pages())
        {
            // Semantically, the page will be shared between the "context struct" and
            // whatever else.
            if info.add_ref(RefKind::Shared).is_err() {
                break;
            }
            // SAFETY: the page is inside the free span the caller's `AddrSpace::mmap` chose,
            // the frame stays allocated while the mapping holds the reference just taken, and
            // the flusher queued below covers the new mapping, so the flush can be skipped.
            let mapped_now = unsafe {
                match mapper.map_phys(page.start_address(), frame.base(), flags, 0) {
                    Some(flush) => {
                        flush.ignore();
                        true
                    }
                    None => false,
                }
            };
            if !mapped_now {
                // The caller holds a reference of its own, so this never frees the frame.
                let _still_referenced = info.remove_ref();
                break;
            }
            flusher.queue(Some(page), frame, None, TlbShootdownActions::NEW_MAPPING);
            mapped = mapped.saturating_add(1);
        }
        if mapped == 0 {
            return Err(Error::new(ENOMEM));
        }

        Ok(Grant {
            base,
            info: GrantInfo {
                page_count: mapped,
                flags,
                mapped: true,
                provider: Provider::AllocatedShared {
                    is_pinned_userscheme_borrow: is_pinned,
                },
            },
        })
    }

    /// Maps `frames` as a shared grant backed by `file_ref` with a shared
    /// per-page [`FmapLease`], so `fork` retains the mapping and `kfunmap` is
    /// delivered once when the last mapping of each page ends.
    #[cfg(feature = "linux_abi")]
    pub fn allocated_shared_with_file_ref(
        frames: &[Frame],
        base: Page,
        flags: PageFlags<RmmA>,
        file_ref: GrantFileRef,
        mapper: &mut PageMapper,
        flusher: &mut Flusher,
    ) -> Result<Grant> {
        let mut grant = Self::allocated_shared(frames, base, flags, mapper, flusher, false)?;
        let lease = Some(Arc::new(FmapLease::new(
            file_ref.base_offset,
            grant.info.page_count,
            flags.has_write(),
        )));
        grant.info.provider = Provider::FmapBorrowed {
            file_ref,
            lease,
            pin_refcount: 0,
        };
        Ok(grant)
    }

    /// Maps the physical run `phys` over `span` with `flags`, installing at most
    /// `MAX_EAGER_PAGES` pages eagerly and leaving the rest for demand faults.
    pub fn physmap(
        phys: Frame,
        span: PageSpan,
        flags: PageFlags<RmmA>,
        mapper: &mut PageMapper,
        flusher: &mut impl GenericFlusher,
    ) -> Result<Grant> {
        Self::physmap_with(phys, span, flags, mapper, flusher, false)
    }

    /// Ferric Oxide: maps the whole physical run `phys` over `span` with `flags`, or nothing
    /// at all. Unlike [`Self::physmap`], no page is left for a demand fault: if a page table
    /// on the span cannot be allocated, the pages and newly linked page tables installed so
    /// far are undone and `ENOMEM` is returned. The host-ring trace mapping uses this so a
    /// failed mapping reaches its reader's fallback instead of faulting later.
    ///
    /// # Errors
    ///
    /// `EPERM` when a page in `phys` is an allocator frame, and `ENOMEM` when a page table on
    /// the span cannot be allocated.
    #[cfg(feature = "trace_host")]
    pub(crate) fn physmap_eager(
        phys: Frame,
        span: PageSpan,
        flags: PageFlags<RmmA>,
        mapper: &mut PageMapper,
        flusher: &mut impl GenericFlusher,
    ) -> Result<Grant> {
        Self::physmap_with(phys, span, flags, mapper, flusher, true)
    }

    fn physmap_with(
        phys: Frame,
        span: PageSpan,
        flags: PageFlags<RmmA>,
        mapper: &mut PageMapper,
        flusher: &mut impl GenericFlusher,
        all_or_nothing: bool,
    ) -> Result<Grant> {
        const MAX_EAGER_PAGES: usize = 4096;

        for i in 0..span.count {
            if let Some(info) = get_page_info(phys.next_by(i)) {
                crate::warn!(
                    "Driver tried to physmap the allocator-frame {phys:?} (info {info:?})!"
                );
                return Err(Error::new(EPERM));
            }
        }

        struct Flush<'a, F: GenericFlusher> {
            flusher: &'a mut F,
            base: Page,
            phys: Frame,
        }
        impl<F: GenericFlusher> RunFlush for Flush<'_, F> {
            fn new_mapping(&mut self, index: usize) {
                self.flusher.queue(
                    Some(self.base.next_by(index)),
                    self.phys.next_by(index),
                    None,
                    TlbShootdownActions::NEW_MAPPING,
                );
            }

            fn unmapped(&mut self, unmapped: Unmapped) {
                match unmapped {
                    Unmapped::Page(address) => self.flusher.queue(
                        None,
                        Frame::containing(address),
                        None,
                        TlbShootdownActions::MOVE,
                    ),
                    Unmapped::Table(table) => self.flusher.queue(
                        None,
                        Frame::containing(table),
                        None,
                        TlbShootdownActions::FREE_TABLE,
                    ),
                }
            }
        }

        let mut flush = Flush {
            flusher,
            base: span.base,
            phys,
        };
        let limit = if all_or_nothing {
            span.count
        } else {
            MAX_EAGER_PAGES
        };
        if physmap_run::map_run(
            mapper,
            physmap_run::Run {
                virt: span.base.start_address(),
                phys: phys.base(),
                pages: span.count,
                limit,
                all_or_nothing,
            },
            flags.write(false),
            &mut flush,
        )
        .is_err()
        {
            return Err(Error::new(ENOMEM));
        }

        Ok(Grant {
            base: span.base,
            info: GrantInfo {
                page_count: span.count,
                flags,
                mapped: true,
                provider: Provider::PhysBorrowed { base: phys },
            },
        })
    }
    pub fn zeroed_phys_contiguous(
        span: PageSpan,
        flags: PageFlags<RmmA>,
        mapper: &mut PageMapper,
        flusher: &mut Flusher,
        mem_policy: NumaMemoryPolicy,
    ) -> Result<Grant, Enomem> {
        let mut frame_allocator = TheFrameAllocator(mem_policy);
        let base = Frame::containing(
            frame_allocator
                .allocate(FrameCount::new(span.count))
                .ok_or(Enomem)?,
        );

        for (i, page) in span.pages().enumerate() {
            let frame = base.next_by(i);

            get_page_info(frame)
                .expect("PageInfo must exist for allocated frame")
                .refcount
                .store(RefCount::One.to_raw(), Ordering::Relaxed);

            // SAFETY: `span` is inside the free range the caller's `AddrSpace::mmap` chose and
            // none of its pages is mapped yet. The frames were just allocated for this grant,
            // and `flusher` queues each new mapping for its shootdown.
            unsafe {
                let result = mapper
                    .map_phys(page.start_address(), frame.base(), flags, 0)
                    .expect("TODO: page table OOM");
                result.ignore();

                flusher.queue(Some(page), frame, None, TlbShootdownActions::NEW_MAPPING);
            }
        }

        Ok(Grant {
            base: span.base,
            info: GrantInfo {
                page_count: span.count,
                flags,
                mapped: true,
                provider: Provider::Allocated {
                    cow_file_ref: None,
                    cow_lease: None,
                    phys_contiguous: true,
                },
            },
        })
    }
    pub fn zeroed(
        span: PageSpan,
        flags: PageFlags<RmmA>,
        mapper: &mut PageMapper,
        flusher: &mut Flusher,
        shared: bool,
    ) -> Result<Grant, Enomem> {
        const MAX_EAGER_PAGES: usize = 16;

        let (the_frame, the_frame_info) = the_zeroed_frame();

        // TODO: Use flush_all after a certain number of pages, otherwise no

        for page in span.pages().take(MAX_EAGER_PAGES) {
            // Good thing with lazy page fault handlers, is that if we fail due to ENOMEM here, we
            // can continue and let the process face the OOM killer later.
            // SAFETY: `span` is inside the free range the caller's `AddrSpace::mmap` chose and
            // none of its pages is mapped yet. The static zeroed frame stays allocated while
            // mapped, and `flusher` queues each new mapping for its shootdown.
            unsafe {
                the_frame_info
                    .add_ref(RefKind::Cow)
                    .expect("the static zeroed frame cannot be shared!");

                let Some(result) = mapper.map_phys(
                    page.start_address(),
                    the_frame.base(),
                    flags.write(false),
                    0,
                ) else {
                    break;
                };
                result.ignore();
                flusher.queue(
                    Some(page),
                    the_frame,
                    None,
                    TlbShootdownActions::NEW_MAPPING,
                );
            }
        }

        Ok(Grant {
            base: span.base,
            info: GrantInfo {
                page_count: span.count,
                flags,
                mapped: true,
                provider: if shared {
                    Provider::AllocatedShared {
                        is_pinned_userscheme_borrow: false,
                    }
                } else {
                    Provider::Allocated {
                        cow_file_ref: None,
                        cow_lease: None,
                        phys_contiguous: false,
                    }
                },
            },
        })
    }

    // XXX: borrow_grant is needed because of the borrow checker (iterator invalidation), maybe
    // borrow_grant/borrow can be abstracted somehow?
    pub fn borrow_grant(
        src_address_space_lock: Arc<AddrSpaceWrapper>,
        src_base: Page,
        dst_base: Page,
        src_info: &GrantInfo,
        _mapper: &mut PageMapper,
        _dst_flusher: &mut impl GenericFlusher,
        _eager: bool,
    ) -> Result<Grant, Enomem> {
        Ok(Grant {
            base: dst_base,
            info: GrantInfo {
                page_count: src_info.page_count,
                flags: src_info.flags,
                mapped: true,
                provider: Provider::External {
                    src_base,
                    address_space: src_address_space_lock,
                    is_pinned_userscheme_borrow: false,
                },
            },
        })
    }

    pub fn borrow_fmap(
        span: PageSpan,
        new_flags: PageFlags<RmmA>,
        file_ref: GrantFileRef,
        src: Option<BorrowedFmapSource<'_>>,
        _lock: &AddrSpaceWrapper,
        mapper: &mut PageMapper,
        flusher: &mut Flusher,
    ) -> Result<Self> {
        if let Some(src) = src {
            let mut guard = src.addr_space_guard;
            // Ferric Oxide: a scheme cannot hand out pages it only borrows (context/reshare.rs).
            super::reshare::check_span(&guard, PageSpan::new(src.src_base, span.count))?;
            if matches!(src.mode, MmapMode::Cow) {
                // Private file mappings own COW references, while retaining their file
                // origin. A write must copy the frame rather than request a lazy mmap.
                for page in PageSpan::new(src.src_base, span.count).pages() {
                    if guard.table.utable.translate(page.start_address()).is_none() {
                        let (_, flush, new_guard) =
                            correct_inner(src.addr_space_lock, guard, page, AccessMode::Read, 0)
                                .map_err(|_| Error::new(EIO))?;
                        crate::tlb_stats::flush_page(flush);
                        guard = new_guard;
                    }
                    let (phys, _) = guard
                        .table
                        .utable
                        .translate(page.start_address())
                        .ok_or(Error::new(EFAULT))?;
                    // Device memory cannot acquire the allocator's COW references.
                    if get_page_info(Frame::containing(phys)).is_none() {
                        return Err(Error::new(EOPNOTSUPP));
                    }
                }
                let cow_lease = Some(Arc::new(FmapLease::new(
                    file_ref.base_offset,
                    span.count,
                    false,
                )));
                let mut src_flusher = Flusher::with_cpu_set(&src.addr_space_lock.used_by);
                return Self::copy_mappings(
                    src.src_base,
                    span.base,
                    span.count,
                    new_flags,
                    &mut guard.table.utable,
                    mapper,
                    &mut src_flusher,
                    flusher,
                    CopyMappingsMode::Owned {
                        cow_file_ref: Some(file_ref),
                        cow_lease,
                    },
                )
                .map_err(|_| Error::new(ENOMEM));
            }
            // Declared after `guard`, so every return drops (and flushes) it before `guard`
            // releases the source address space's lock, as `Flusher::flush` requires. It holds
            // the source remaps until then: the old translations and old CoW frames they leave
            // must be shot down and released on the error paths too. `correct_inner` may release
            // the lock and does take `guard` with it on failure, so the queue is flushed before
            // each call and is empty if one fails.
            let mut src_flusher = Flusher::with_cpu_set(&src.addr_space_lock.used_by);
            // On failure, the error and how many pages were mapped before it.
            let result: core::result::Result<(), (usize, Error)> = 'pages: {
                for (mapped, dst_page) in span.pages().enumerate() {
                    let src_page = src.src_base.next_by(dst_page.offset_from(span.base));

                    // TODO: Error code for "scheme responded with unmapped page"?
                    let (frame, page_flags) =
                        match guard.table.utable.translate(src_page.start_address()) {
                            Some((phys, page_flags)) => (Frame::containing(phys), page_flags),
                            // TODO: ensure the correct context is hardblocked, if necessary
                            None => {
                                src_flusher.flush();
                                let Ok((frame, _, new_guard)) = correct_inner(
                                    src.addr_space_lock,
                                    guard,
                                    src_page,
                                    AccessMode::Read,
                                    0,
                                ) else {
                                    break 'pages Err((mapped, Error::new(EIO)));
                                };
                                let page_flags = new_guard
                                    .table
                                    .utable
                                    .translate(src_page.start_address())
                                    .expect("correct_inner mapped the page")
                                    .1;
                                guard = new_guard;
                                (frame, page_flags)
                            }
                        };

                    let frame = if let Some(page_info) = get_page_info(frame) {
                        match page_info.add_ref(RefKind::Shared) {
                            Ok(()) => frame,
                            Err(AddRefError::CowToShared) => {
                                let Ok(CowResult {
                                    new_frame: new_cow_frame,
                                    old_frame,
                                }) = cow(frame, page_info, RefKind::Shared)
                                else {
                                    break 'pages Err((mapped, Error::new(ENOMEM)));
                                };

                                // SAFETY: `guard` holds the source address space's lock, so no
                                // other thread can change its tables. Remapping the page to the
                                // private copy leaves the old translation cached;
                                // `flush.ignore()` is sound because the remap and the old frame
                                // are queued on `src_flusher`, so the old frame is freed only
                                // after every CPU using the source address space, this one
                                // included, has dropped the old translation.
                                let old_flags = unsafe {
                                    let (old_flags, _, flush) = guard
                                        .table
                                        .utable
                                        .remap_with_full(src_page.start_address(), |_, flags| {
                                            Some((new_cow_frame.base(), flags))
                                        })
                                        .expect("page did exist");
                                    flush.ignore();
                                    old_flags
                                };
                                src_flusher.queue(
                                    Some(src_page),
                                    frame,
                                    None,
                                    TlbShootdownActions::change_of_flags(old_flags, new_flags),
                                );
                                if let Some(old_frame) = old_frame {
                                    src_flusher.queue(
                                        Some(src_page),
                                        old_frame,
                                        None,
                                        TlbShootdownActions::FREE,
                                    );
                                }

                                // TODO: there used to be an additional remove_ref here, was that
                                // correct?

                                new_cow_frame
                            }
                            Err(AddRefError::SharedToCow) => unreachable!(),
                            Err(AddRefError::RcOverflow) => {
                                break 'pages Err((mapped, Error::new(ENOMEM)));
                            }
                        }
                    } else {
                        frame
                    };

                    let dst_flags = new_flags
                        // FIXME make sure this stays in sync with the MemoryType flags
                        .uncacheable(page_flags.has_flag(RmmA::ENTRY_FLAG_UNCACHEABLE))
                        .device_memory(page_flags.has_flag(RmmA::ENTRY_FLAG_DEVICE_MEMORY))
                        .write_combining(page_flags.has_flag(RmmA::ENTRY_FLAG_WRITE_COMBINING));
                    // SAFETY: the caller holds the destination's lock and the span is free; the
                    // tables this unlinks on failure go to `flusher`, which frees them only
                    // after its shootdown. The new mapping needs no local flush: `flusher`
                    // covers it as NEW_MAPPING.
                    let dst_mapped = unsafe {
                        mapper
                            .map_phys_or_unlink(
                                dst_page.start_address(),
                                frame.base(),
                                dst_flags,
                                &mut queue_undone_borrow(flusher),
                            )
                            .map(|flush| flush.ignore())
                    };
                    if dst_mapped.is_none() {
                        // Release the reference taken for this page above.
                        flusher.queue(Some(dst_page), frame, None, TlbShootdownActions::FREE);
                        break 'pages Err((mapped, Error::new(ENOMEM)));
                    }
                    flusher.queue(
                        Some(dst_page),
                        frame,
                        None,
                        TlbShootdownActions::NEW_MAPPING,
                    );
                }
                Ok(())
            };
            if let Err((mapped, err)) = result {
                // No grant will own the pages mapped so far: unmap them and release the
                // reference each one took, after the destination's shootdown.
                // SAFETY: as for the mappings above.
                unsafe {
                    mapper.unmap_span_deferring_tables(
                        span.base.start_address(),
                        mapped,
                        &mut queue_undone_borrow(flusher),
                    )
                };
                return Err(err);
            }
            drop(src_flusher);
        }

        let lease = Some(Arc::new(FmapLease::new(
            file_ref.base_offset,
            span.count,
            new_flags.has_write(),
        )));
        Ok(Self {
            base: span.base,
            info: GrantInfo {
                page_count: span.count,
                mapped: true,
                flags: new_flags,
                provider: Provider::FmapBorrowed {
                    file_ref,
                    lease,
                    pin_refcount: 0,
                },
            },
        })
    }

    /// Borrow all pages in the range `[src_base, src_base+page_count)` from `src_address_space`,
    /// mapping them into `[dst_base, dst_base+page_count)`. The destination pages will lazily read
    /// the page tables of the source pages, but once present in the destination address space,
    /// pages that are unmaped or moved will not be made visible to the destination address space.
    pub fn borrow(
        src_address_space_lock: Arc<AddrSpaceWrapper>,
        src_address_space: &mut AddrSpace,
        src_base: Page,
        dst_base: Page,
        page_count: usize,
        map_flags: MapFlags,
        dst_mapper: &mut PageMapper,
        dst_flusher: &mut Flusher,
        eager: bool,
        _allow_phys: bool,
        is_pinned_userscheme_borrow: bool,
    ) -> Result<Grant> {
        let flags = page_flags(map_flags);

        const MAX_EAGER_PAGES: usize = 4096;

        let src_span = PageSpan::new(src_base, page_count);
        let mut prev_span = None;

        // Ferric Oxide: borrowed pages cannot be borrowed again (context/reshare.rs). Checked
        // before the loop below pins anything.
        super::reshare::check_span(src_address_space, src_span)?;

        for (src_grant_base, src_grant) in src_address_space.grants.conflicts_mut(src_span) {
            let grant_span = PageSpan::new(src_grant_base, src_grant.page_count);
            let prev_span = prev_span.replace(grant_span);

            if prev_span.is_none() && src_grant_base > src_base {
                crate::warn!(
                    "Grant too far away, prev_span {:?} src_base {:?} grant base {:?} grant {:#?}",
                    prev_span,
                    src_base,
                    src_grant_base,
                    src_grant
                );
                return Err(Error::new(EINVAL));
            } else if let Some(prev) = prev_span
                && prev.end() != src_grant_base
            {
                crate::warn!(
                    "Hole between grants, prev_span {:?} src_base {:?} grant base {:?} grant {:#?}",
                    prev_span,
                    src_base,
                    src_grant_base,
                    src_grant
                );
                return Err(Error::new(EINVAL));
            }

            if !src_grant.can_have_flags(map_flags) {
                return Err(Error::new(EPERM));
            }
        }

        let Some(last_span) = prev_span else {
            crate::warn!("Called Grant::borrow, but no grants were there!");
            return Err(Error::new(EINVAL));
        };

        if last_span.end() < src_span.end() {
            crate::warn!("Requested end page too far away from last grant");
            return Err(Error::new(EINVAL));
        }
        if eager {
            for (i, page) in PageSpan::new(src_base, page_count)
                .pages()
                .enumerate()
                .take(MAX_EAGER_PAGES)
            {
                let Some((phys, _)) = src_address_space
                    .table
                    .utable
                    .translate(page.start_address())
                else {
                    continue;
                };

                let writable = match get_page_info(Frame::containing(phys)) {
                    None => true,
                    Some(i) => {
                        if i.add_ref(RefKind::Shared).is_err() {
                            continue;
                        };

                        i.allows_writable()
                    }
                };

                unsafe {
                    let flush = dst_mapper
                        .map_phys(
                            dst_base.next_by(i).start_address(),
                            phys,
                            flags.write(flags.has_write() && writable),
                            0,
                        )
                        .ok_or(Error::new(ENOMEM))?;
                    flush.ignore();

                    dst_flusher.queue(
                        Some(dst_base.next_by(i)),
                        Frame::containing(phys),
                        None,
                        TlbShootdownActions::NEW_MAPPING,
                    );
                }
            }
        }

        // Ferric Oxide: pin the source's fmap-borrowed grants only once nothing above can fail.
        // `unmap` of the returned grant drops these pins again; a pin taken before an error
        // return above was never dropped, and the source's exit then panicked unmapping it.
        for (_, src_grant) in src_address_space.grants.conflicts_mut(src_span) {
            if let Provider::FmapBorrowed {
                ref mut pin_refcount,
                ..
            } = src_grant.provider
            {
                *pin_refcount += 1;
            }
        }

        Ok(Grant {
            base: dst_base,
            info: GrantInfo {
                page_count,
                flags,
                mapped: true,
                provider: Provider::External {
                    address_space: src_address_space_lock,
                    src_base,
                    is_pinned_userscheme_borrow,
                },
            },
        })
    }
    pub fn copy_mappings(
        src_base: Page,
        dst_base: Page,
        page_count: usize,
        flags: PageFlags<RmmA>,
        src_mapper: &mut PageMapper,
        dst_mapper: &mut PageMapper,
        src_flusher: &mut Flusher,
        dst_flusher: &mut impl GenericFlusher,
        mode: CopyMappingsMode,
    ) -> Result<Grant, Enomem> {
        let (allows_writable, rk, is_fmap_borrowed) = match mode {
            CopyMappingsMode::Owned { .. } => (false, RefKind::Cow, false),
            CopyMappingsMode::Borrowed => (true, RefKind::Shared, false),
            CopyMappingsMode::FmapBorrowed { .. } => (true, RefKind::Shared, true),
        };

        // TODO: Page table iterator
        let copy_res: Result<(), usize> = 'pages: {
            for page_idx in 0..page_count {
                let src_page = src_base.next_by(page_idx);
                let dst_page = dst_base.next_by(page_idx).start_address();

                let (src_frame, src_pte_flags) = match rk {
                    RefKind::Cow => {
                        // SAFETY: caller holds the source address space lock; revoking write
                        // permission for CoW is flushed on `src_flusher` before the lock drops.
                        let Some((_, phys)) = (unsafe {
                            src_mapper
                                .remap_with(src_page.start_address(), |flags| flags.write(false))
                                .map(|(f, phys, flush)| {
                                    flush.ignore();
                                    (f, phys)
                                })
                        }) else {
                            // Page is not mapped, let the page fault handler take care of that (initializing
                            // it to zero).
                            //
                            // TODO: If eager, allocate zeroed page if writable, or use *the* zeroed page (also
                            // for read-only)?
                            continue;
                        };
                        let frame = Frame::containing(phys);
                        src_flusher.queue(
                            Some(src_page),
                            frame,
                            None,
                            TlbShootdownActions::REVOKE_WRITE,
                        );
                        (frame, flags)
                    }
                    RefKind::Shared if is_fmap_borrowed => {
                        let Some((phys, pte_flags)) = src_mapper.translate(src_page.start_address())
                        else {
                            continue;
                        };
                        (Frame::containing(phys), pte_flags)
                    }
                    RefKind::Shared => {
                        if let Some((phys, pte_flags)) =
                            src_mapper.translate(src_page.start_address())
                        {
                            (Frame::containing(phys), pte_flags)
                        } else {
                            // TODO: Omit the unnecessary subsequent add_ref call.
                            let must_be_zero = true;
                            let Ok(new_frame) = init_frame(RefCount::One, must_be_zero) else {
                                break 'pages Err(page_idx);
                            };
                            // SAFETY: caller holds the source address space lock and `src_page`
                            // is unmapped; any intermediate tables unlinked on failure are freed
                            // after shootdown via `queue_undone_borrow(src_flusher)`.
                            let mapped = unsafe {
                                src_mapper
                                    .map_phys_or_unlink(
                                        src_page.start_address(),
                                        new_frame.base(),
                                        flags,
                                        &mut queue_undone_borrow(src_flusher),
                                    )
                                    .map(|flush| flush.ignore())
                            };
                            if mapped.is_none() {
                                src_flusher.queue(
                                    Some(src_page),
                                    new_frame,
                                    None,
                                    TlbShootdownActions::FREE,
                                );
                                break 'pages Err(page_idx);
                            }
                            src_flusher.queue(
                                Some(src_page),
                                new_frame,
                                None,
                                TlbShootdownActions::NEW_MAPPING,
                            );

                            (new_frame, flags)
                        }
                    }
                };

                let src_frame = if let Some(src_page_info) = get_page_info(src_frame) {
                    match src_page_info.add_ref(rk) {
                        Ok(()) => src_frame,
                        Err(AddRefError::CowToShared) => {
                            let Ok(CowResult {
                                new_frame,
                                old_frame,
                            }) = cow(src_frame, src_page_info, rk)
                            else {
                                break 'pages Err(page_idx);
                            };
                            if let Some(old_frame) = old_frame {
                                src_flusher.queue(
                                    Some(src_page),
                                    old_frame,
                                    None,
                                    TlbShootdownActions::FREE,
                                );
                            }

                            // SAFETY: caller holds the source address space lock; remapping to
                            // the copied frame flushes the local PTE immediately and queues
                            // shootdown on `src_flusher`.
                            unsafe {
                                if let Some((_flags, phys, flush)) = src_mapper
                                    .remap_with_full(src_page.start_address(), |_, f| {
                                        Some((new_frame.base(), f))
                                    })
                                {
                                    crate::tlb_stats::flush_page(flush);

                                    src_flusher.queue(
                                        Some(src_page),
                                        Frame::containing(phys),
                                        None,
                                        TlbShootdownActions::MOVE,
                                    );
                                }
                            }

                            new_frame
                        }
                        // Cannot be shared and CoW simultaneously.
                        Err(AddRefError::SharedToCow) => {
                            // The call to cow() later implicitly removes one ref, so add it here
                            // first, even if Shared.
                            if src_page_info.add_ref(RefKind::Shared) == Err(AddRefError::RcOverflow)
                            {
                                break 'pages Err(page_idx);
                            }

                            let Ok(CowResult {
                                new_frame,
                                old_frame,
                            }) = cow(src_frame, src_page_info, rk)
                            else {
                                break 'pages Err(page_idx);
                            };
                            if let Some(old_frame) = old_frame {
                                src_flusher.queue(
                                    Some(src_page),
                                    old_frame,
                                    None,
                                    TlbShootdownActions::FREE,
                                );
                            }
                            new_frame
                        }
                        Err(AddRefError::RcOverflow) => break 'pages Err(page_idx),
                    }
                } else if is_fmap_borrowed {
                    // Device/MMIO frames borrowed from a scheme (e.g. PCI BARs) have no
                    // allocator `PageInfo`; preserve their physical frame without refcounting.
                    src_frame
                } else {
                    panic!("allocated page was not present in the global page array");
                };

                let dst_page_flags = if is_fmap_borrowed {
                    flags
                        .write(flags.has_write() && allows_writable)
                        .uncacheable(src_pte_flags.has_flag(RmmA::ENTRY_FLAG_UNCACHEABLE))
                        .device_memory(src_pte_flags.has_flag(RmmA::ENTRY_FLAG_DEVICE_MEMORY))
                        .write_combining(src_pte_flags.has_flag(RmmA::ENTRY_FLAG_WRITE_COMBINING))
                } else {
                    flags.write(flags.has_write() && allows_writable)
                };

                // SAFETY: caller holds the destination address space lock and the destination
                // span is unmapped; any partially allocated tables on OOM are unlinked and
                // freed via `queue_undone_borrow(dst_flusher)`.
                let mapped = unsafe {
                    dst_mapper
                        .map_phys_or_unlink(
                            dst_page,
                            src_frame.base(),
                            dst_page_flags,
                            &mut queue_undone_borrow(dst_flusher),
                        )
                        .map(|flush| flush.ignore())
                };
                if mapped.is_none() {
                    // Release the reference acquired for `src_frame` (no-op for device frames).
                    dst_flusher.queue(
                        Some(dst_base.next_by(page_idx)),
                        src_frame,
                        None,
                        TlbShootdownActions::FREE,
                    );
                    break 'pages Err(page_idx);
                }

                dst_flusher.queue(
                    Some(dst_base.next_by(page_idx)),
                    src_frame,
                    None,
                    TlbShootdownActions::NEW_MAPPING,
                );
            }
            Ok(())
        };

        if let Err(mapped_count) = copy_res {
            // Undo all mappings installed before the failure so `copy_mappings`
            // is strictly all-or-nothing and never leaks frame refs or page tables.
            // SAFETY: caller holds the destination address space lock and owns all
            // entries installed in `[dst_base, dst_base + mapped_count)` above.
            unsafe {
                dst_mapper.unmap_span_deferring_tables(
                    dst_base.start_address(),
                    mapped_count,
                    &mut queue_undone_borrow(dst_flusher),
                );
            }
            return Err(Enomem);
        }

        Ok(Grant {
            base: dst_base,
            info: GrantInfo {
                page_count,
                flags,
                mapped: true,
                provider: match mode {
                    CopyMappingsMode::Owned {
                        cow_file_ref,
                        cow_lease,
                    } => Provider::Allocated {
                        cow_file_ref,
                        cow_lease,
                        phys_contiguous: false,
                    },
                    CopyMappingsMode::Borrowed => Provider::AllocatedShared {
                        is_pinned_userscheme_borrow: false,
                    },
                    CopyMappingsMode::FmapBorrowed { file_ref, lease } => Provider::FmapBorrowed {
                        file_ref,
                        lease,
                        pin_refcount: 0,
                    },
                },
            },
        })
    }
    /// Moves a grant to `dst_base`, in `dst_mapper`'s address space or, without one, within
    /// `src_mapper`'s.
    ///
    /// Every destination page is mapped before any source page is unmapped. A failure then
    /// leaves the source untouched and is undone in the destination alone, and no page table on
    /// a destination path can be emptied (and queued for freeing) by a source unmap in between,
    /// which would make the next destination page need a new table again.
    ///
    /// # Errors
    ///
    /// `ENOMEM` when the destination needs a page table and no frame is free. Nothing has moved
    /// then: the source maps every page as before, the grant still describes the source, and
    /// the destination mappings and page tables made so far are queued for removal on the
    /// destination's flusher (`src_flusher` within one address space).
    pub fn transfer(
        &mut self,
        dst_base: Page,
        flags: PageFlags<RmmA>,
        src_mapper: &mut PageMapper,
        dst_mapper: Option<&mut PageMapper>,
        src_flusher: &mut Flusher,
        dst_flusher: &mut impl GenericFlusher,
    ) -> Result<()> {
        assert!(!self.info.is_pinned());

        // TODO: Validate flags?
        let span = self.span();
        let src_frame = |mapper: &PageMapper, i: usize| {
            mapper
                .translate(span.base.next_by(i).start_address())
                .map(|(phys, _)| phys)
        };
        // SAFETY: the destination span is free (the caller checked it against the grants), the
        // frames are the grant's own, and the undo only queues what it removes on the flusher
        // of the address space it removes it from, which shoots it down before anything is
        // freed. Within one address space that is `src_flusher`: `dst_flusher` is then a
        // `NopFlusher`, which would free an emptied table at once.
        let mapped = unsafe {
            match dst_mapper {
                Some(dst_mapper) => dst_mapper.map_span_or_none(
                    dst_base.start_address(),
                    span.count,
                    flags,
                    |_, i| src_frame(src_mapper, i),
                    &mut queue_undone_move(dst_flusher),
                ),
                None => src_mapper.map_span_or_none(
                    dst_base.start_address(),
                    span.count,
                    flags,
                    src_frame,
                    &mut queue_undone_move(src_flusher),
                ),
            }
        };
        if mapped.is_err() {
            return Err(Error::new(ENOMEM));
        }

        for src_page in span.pages() {
            // SAFETY: the grant owns these pages, and `src_flusher` shoots down the old
            // translations (and the emptied page tables) before anything they held is freed.
            let Some((phys, lvl)) = (unsafe {
                src_mapper
                    .unmap_phys_deferring_tables(
                        src_page.start_address(),
                        &mut queue_table_free(src_flusher),
                    )
                    .map(|(phys, lvl, _flags, flush)| {
                        flush.ignore();
                        (phys, lvl)
                    })
            }) else {
                continue;
            };
            // TODO: huge pages
            debug_assert_eq!(lvl, 0, "no userspace pages have huge mappings");

            let dst_page = dst_base.next_by(src_page.offset_from(span.base));
            src_flusher.queue(
                Some(src_page),
                Frame::containing(phys),
                None,
                TlbShootdownActions::MOVE,
            );
            dst_flusher.queue(
                Some(dst_page),
                Frame::containing(phys),
                None,
                TlbShootdownActions::NEW_MAPPING,
            );
        }

        self.base = dst_base;
        Ok(())
    }

    // Caller must check this doesn't violate access rights for e.g. shared memory.
    pub fn remap(
        &mut self,
        mapper: &mut PageMapper,
        flusher: &mut Flusher,
        new_flags: PageFlags<RmmA>,
    ) {
        assert!(self.info.mapped);

        for page in self.span().pages() {
            unsafe {
                // Lazy mappings don't require remapping, as info.flags will be updated.
                let Some((old_flags, phys, flush)) =
                    mapper.remap_with_full(page.start_address(), |same_phys, old_flags| {
                        if !old_flags.has_write() && new_flags.has_write() {
                            // Page flags will be updated in [`correct_inner`].
                            None
                        } else {
                            Some((same_phys, new_flags))
                        }
                    })
                else {
                    continue;
                };
                flush.ignore();
                //crate::info!("Remapped page {:?} (frame {:?})", page, Frame::containing(mapper.translate(page.start_address()).unwrap().0));
                flusher.queue(
                    Some(page),
                    Frame::containing(phys),
                    None,
                    TlbShootdownActions::change_of_flags(old_flags, new_flags),
                );
            }
        }

        self.info.flags = new_flags;
    }

    #[must_use = "will not unmap itself"]
    pub fn unmap(
        mut self,
        mapper: &mut PageMapper,
        flusher: &mut impl GenericFlusher,
        token: &mut CleanLockToken,
    ) -> UnmapResult {
        assert!(self.info.mapped);
        assert!(!self.info.is_pinned());

        if let Provider::External {
            ref address_space,
            src_base,
            ..
        } = self.info.provider
        {
            let mut guard = address_space.acquire_write(token.downgrade());

            for (_, grant) in guard
                .grants
                .conflicts_mut(PageSpan::new(src_base, self.info.page_count))
            {
                match grant.provider {
                    Provider::FmapBorrowed {
                        ref mut pin_refcount,
                        ..
                    } => {
                        *pin_refcount = pin_refcount
                            .checked_sub(1)
                            .expect("fmap pinning code is wrong")
                    }
                    _ => continue,
                }
            }
        }

        let is_phys_contiguous = matches!(
            self.info.provider,
            Provider::Allocated {
                phys_contiguous: true,
                ..
            }
        );

        // TODO: Add old debug assertions back, into Flusher.
        let is_fmap_shared = match self.info.provider {
            Provider::Allocated { .. } => Some(false),
            Provider::AllocatedShared { .. } => None,
            Provider::External { .. } => None,
            Provider::PhysBorrowed { .. } => None,
            Provider::FmapBorrowed { .. } => Some(true),
        };

        if is_phys_contiguous {
            let (phys_base, _) = mapper.translate(self.base.start_address()).unwrap();
            let base_frame = Frame::containing(phys_base);
            let mut mapped_index = 0usize;

            // SAFETY: the caller holds this address space's lock and the grant owns the span.
            unsafe {
                mapper.unmap_span_deferring_tables_with(
                    self.base.start_address(),
                    self.info.page_count,
                    &mut |item| match item {
                        UnmappedSpan::Table(table) => flusher.queue(
                            None,
                            Frame::containing(table),
                            None,
                            TlbShootdownActions::FREE_TABLE,
                        ),
                        UnmappedSpan::Page {
                            virt, phys, level, ..
                        } => {
                            // TODO: huge pages
                            debug_assert_eq!(level, 0);
                            assert_eq!(virt, self.base.next_by(mapped_index).start_address());
                            assert_eq!(phys, base_frame.next_by(mapped_index).base());
                            mapped_index = mapped_index.saturating_add(1);
                        }
                    },
                );
            }
            assert_eq!(
                mapped_index, self.info.page_count,
                "all physborrowed grants must be fully Present in the page tables"
            );

            flusher.queue(
                Some(self.base),
                base_frame,
                Some(NonZeroUsize::new(self.info.page_count).unwrap()),
                TlbShootdownActions::FREE,
            );
        } else {
            // SAFETY: the caller holds this address space's lock and the grant owns the span.
            unsafe {
                mapper.unmap_span_deferring_tables_with(
                    self.base.start_address(),
                    self.info.page_count,
                    &mut |item| match item {
                        UnmappedSpan::Table(table) => flusher.queue(
                            None,
                            Frame::containing(table),
                            None,
                            TlbShootdownActions::FREE_TABLE,
                        ),
                        UnmappedSpan::Page {
                            virt, phys, level, ..
                        } => {
                            // TODO: huge pages
                            debug_assert_eq!(level, 0, "no userspace pages have huge mappings");
                            flusher.queue(
                                Some(Page::containing_address(virt)),
                                Frame::containing(phys),
                                None,
                                TlbShootdownActions::FREE,
                            );
                        }
                    },
                );
            }
        }

        self.info.mapped = false;

        // Dummy value, won't be read.
        let provider = core::mem::replace(
            &mut self.info.provider,
            Provider::AllocatedShared {
                is_pinned_userscheme_borrow: false,
            },
        );

        let mut munmap_flags = MunmapFlags::empty();
        munmap_flags.set(
            MunmapFlags::NEEDS_SYNC,
            is_fmap_shared.unwrap_or(false) && self.info.flags.has_write(),
        );

        let release_leased = |mut file_ref: GrantFileRef,
                              lease: Option<Arc<FmapLease>>,
                              page_count: usize|
         -> UnmapResult {
            let mut flags = munmap_flags;
            if let Some(lease) = lease {
                if lease.orig_writable() {
                    flags.insert(MunmapFlags::NEEDS_SYNC);
                }
                let mut released =
                    lease.release_range(file_ref.base_offset / PAGE_SIZE, page_count);
                if let Some((first_off, first_sz)) = released.first().copied() {
                    file_ref.base_offset = first_off;
                    let extra_ranges = released.split_off(1);
                    UnmapResult {
                        size: first_sz,
                        file_desc: Some(file_ref),
                        flags,
                        extra_ranges,
                    }
                } else {
                    // Other forked address spaces still map every page in this
                    // slice: drop our description Arc without calling `kfunmap`.
                    UnmapResult {
                        size: 0,
                        file_desc: Some(file_ref),
                        flags,
                        extra_ranges: Vec::new(),
                    }
                }
            } else {
                UnmapResult {
                    size: page_count.saturating_mul(PAGE_SIZE),
                    file_desc: Some(file_ref),
                    flags,
                    extra_ranges: Vec::new(),
                }
            }
        };

        match provider {
            Provider::Allocated {
                cow_file_ref: Some(file_ref),
                cow_lease,
                ..
            } => release_leased(file_ref, cow_lease, self.info.page_count),
            Provider::Allocated {
                cow_file_ref: None, ..
            } => UnmapResult {
                size: self.info.page_count.saturating_mul(PAGE_SIZE),
                file_desc: None,
                flags: munmap_flags,
                extra_ranges: Vec::new(),
            },
            Provider::FmapBorrowed {
                file_ref, lease, ..
            } => release_leased(file_ref, lease, self.info.page_count),
            _ => UnmapResult {
                size: self.info.page_count.saturating_mul(PAGE_SIZE),
                file_desc: None,
                flags: munmap_flags,
                extra_ranges: Vec::new(),
            },
        }
    }

    /// Extract out a region into a separate grant. The return value is as
    /// follows: (before, new split, after). Before and after may be `None`,
    /// which occurs when the split off region is at the start or end of the
    /// page respectively.
    ///
    /// # Panics
    ///
    /// Panics if the start or end addresses of the region is not aligned to the
    /// page size. To round up the size to the nearest page size, use `.round()`
    /// on the region.
    ///
    /// Also panics if the given region isn't completely contained within the
    /// grant. Use `grant.intersect` to find a sub-region that works.
    pub fn span(&self) -> PageSpan {
        PageSpan::new(self.base, self.info.page_count)
    }
    pub fn extract(mut self, span: PageSpan) -> Option<(Option<Grant>, Grant, Option<Grant>)> {
        assert!(self.info.can_extract(false));

        let (before_span, this_span, after_span) = self.span().slice(span);

        let before_grant = before_span.map(|span| Grant {
            base: span.base,
            info: GrantInfo {
                flags: self.info.flags,
                mapped: self.info.mapped,
                page_count: span.count,
                provider: match self.info.provider {
                    Provider::External {
                        ref address_space,
                        src_base,
                        ..
                    } => Provider::External {
                        address_space: Arc::clone(address_space),
                        src_base,
                        is_pinned_userscheme_borrow: false,
                    },
                    Provider::Allocated {
                        ref cow_file_ref,
                        ref cow_lease,
                        ..
                    } => Provider::Allocated {
                        cow_file_ref: cow_file_ref.clone(),
                        cow_lease: cow_lease.clone(),
                        phys_contiguous: false,
                    },
                    Provider::AllocatedShared { .. } => Provider::AllocatedShared {
                        is_pinned_userscheme_borrow: false,
                    },
                    Provider::PhysBorrowed { base } => Provider::PhysBorrowed { base },
                    Provider::FmapBorrowed {
                        ref file_ref,
                        ref lease,
                        ..
                    } => Provider::FmapBorrowed {
                        file_ref: file_ref.clone(),
                        lease: lease.clone(),
                        pin_refcount: 0,
                    },
                },
            },
        });

        let middle_page_offset = before_grant.as_ref().map_or(0, |g| g.info.page_count);

        match self.info.provider {
            Provider::PhysBorrowed { ref mut base } => *base = base.next_by(middle_page_offset),
            Provider::FmapBorrowed {
                ref mut file_ref, ..
            }
            | Provider::Allocated {
                cow_file_ref: Some(ref mut file_ref),
                ..
            } => file_ref.base_offset += middle_page_offset * PAGE_SIZE,
            Provider::Allocated {
                cow_file_ref: None, ..
            }
            | Provider::AllocatedShared { .. }
            | Provider::External { .. } => (),
        }

        let after_grant = after_span.map(|span| Grant {
            base: span.base,
            info: GrantInfo {
                flags: self.info.flags,
                mapped: self.info.mapped,
                page_count: span.count,
                provider: match self.info.provider {
                    Provider::Allocated {
                        cow_file_ref: None, ..
                    } => Provider::Allocated {
                        cow_file_ref: None,
                        cow_lease: None,
                        phys_contiguous: false,
                    },
                    Provider::AllocatedShared { .. } => Provider::AllocatedShared {
                        is_pinned_userscheme_borrow: false,
                    },
                    Provider::Allocated {
                        cow_file_ref: Some(ref file_ref),
                        ref cow_lease,
                        ..
                    } => Provider::Allocated {
                        cow_file_ref: Some(GrantFileRef {
                            base_offset: file_ref.base_offset + this_span.count * PAGE_SIZE,
                            description: Arc::clone(&file_ref.description),
                        }),
                        cow_lease: cow_lease.clone(),
                        phys_contiguous: false,
                    },
                    Provider::External {
                        ref address_space,
                        src_base,
                        ..
                    } => Provider::External {
                        address_space: Arc::clone(address_space),
                        src_base,
                        is_pinned_userscheme_borrow: false,
                    },

                    Provider::PhysBorrowed { base } => Provider::PhysBorrowed {
                        base: base.next_by(this_span.count),
                    },
                    Provider::FmapBorrowed {
                        ref file_ref,
                        ref lease,
                        ..
                    } => Provider::FmapBorrowed {
                        file_ref: GrantFileRef {
                            base_offset: file_ref.base_offset + this_span.count * PAGE_SIZE,
                            description: Arc::clone(&file_ref.description),
                        },
                        lease: lease.clone(),
                        pin_refcount: 0,
                    },
                },
            },
        });

        self.base = this_span.base;
        self.info.page_count = this_span.count;

        Some((before_grant, self, after_grant))
    }
}
impl GrantInfo {
    pub fn is_pinned(&self) -> bool {
        matches!(
            self.provider,
            Provider::External {
                is_pinned_userscheme_borrow: true,
                ..
            } | Provider::AllocatedShared {
                is_pinned_userscheme_borrow: true,
                ..
            } | Provider::FmapBorrowed {
                pin_refcount: 1..,
                ..
            }
        )
    }
    pub fn can_extract(&self, unpin: bool) -> bool {
        (!self.is_pinned() || unpin)
            | matches!(
                self.provider,
                Provider::Allocated {
                    phys_contiguous: true,
                    ..
                }
            )
    }
    pub fn unpin(&mut self) {
        if let Provider::External {
            ref mut is_pinned_userscheme_borrow,
            ..
        }
        | Provider::AllocatedShared {
            ref mut is_pinned_userscheme_borrow,
            ..
        } = self.provider
        {
            *is_pinned_userscheme_borrow = false;
        }
    }

    pub fn flags(&self) -> PageFlags<RmmA> {
        self.flags
    }
    pub fn page_count(&self) -> usize {
        self.page_count
    }
    pub fn can_have_flags(&self, flags: MapFlags) -> bool {
        // TODO: read (some architectures support execute-only pages)
        let is_downgrade = (self.flags.has_write() || !flags.contains(MapFlags::PROT_WRITE))
            && (self.flags.has_execute() || !flags.contains(MapFlags::PROT_EXEC));

        match self.provider {
            Provider::Allocated { .. } => true,
            _ => is_downgrade,
        }
    }

    pub fn can_be_merged_if_adjacent(&self, with: &Self) -> bool {
        if self.mapped != with.mapped || self.flags.data() != with.flags.data() {
            return false;
        }

        match (&self.provider, &with.provider) {
            (
                Provider::Allocated {
                    cow_file_ref: None,
                    phys_contiguous: false,
                    ..
                },
                Provider::Allocated {
                    cow_file_ref: None,
                    phys_contiguous: false,
                    ..
                },
            ) => true,
            //(Provider::PhysBorrowed { base: ref lhs }, Provider::PhysBorrowed { base: ref rhs }) => lhs.next_by(self.page_count) == rhs.clone(),
            //(Provider::External { address_space: ref lhs_space, src_base: ref lhs_base, cow: lhs_cow, .. }, Provider::External { address_space: ref rhs_space, src_base: ref rhs_base, cow: rhs_cow, .. }) => Arc::ptr_eq(lhs_space, rhs_space) && lhs_cow == rhs_cow && lhs_base.next_by(self.page_count) == rhs_base.clone(),
            _ => false,
        }
    }
    pub fn grant_flags(&self) -> GrantFlags {
        let mut flags = GrantFlags::empty();
        // TODO: has_read
        flags.set(GrantFlags::GRANT_READ, true);

        flags.set(GrantFlags::GRANT_WRITE, self.flags.has_write());
        flags.set(GrantFlags::GRANT_EXEC, self.flags.has_execute());

        // TODO: Set GRANT_LAZY

        match self.provider {
            Provider::External {
                is_pinned_userscheme_borrow,
                ..
            } => {
                flags.set(GrantFlags::GRANT_PINNED, is_pinned_userscheme_borrow);
                flags |= GrantFlags::GRANT_SHARED;
            }
            Provider::Allocated {
                ref cow_file_ref,
                phys_contiguous,
                ..
            } => {
                // !GRANT_SHARED is equivalent to "GRANT_PRIVATE"
                flags.set(GrantFlags::GRANT_SCHEME, cow_file_ref.is_some());
                flags.set(GrantFlags::GRANT_PHYS_CONTIGUOUS, phys_contiguous);
            }
            Provider::AllocatedShared {
                is_pinned_userscheme_borrow,
            } => {
                flags |= GrantFlags::GRANT_SHARED;
                flags.set(GrantFlags::GRANT_PINNED, is_pinned_userscheme_borrow);
            }
            Provider::PhysBorrowed { .. } => {
                flags |= GrantFlags::GRANT_SHARED | GrantFlags::GRANT_PHYS;
            }
            Provider::FmapBorrowed { .. } => {
                flags |= GrantFlags::GRANT_SHARED | GrantFlags::GRANT_SCHEME;
            }
        }

        flags
    }
    pub fn file_ref(&self) -> Option<&GrantFileRef> {
        match self.provider {
            Provider::FmapBorrowed { ref file_ref, .. }
            | Provider::Allocated {
                cow_file_ref: Some(ref file_ref),
                ..
            } => Some(file_ref),
            _ => None,
        }
    }
}

impl Drop for GrantInfo {
    #[track_caller]
    fn drop(&mut self) {
        // XXX: This will not show the address...
        assert!(
            !self.mapped,
            "Grant dropped while still mapped: {:#x?}",
            self
        );
    }
}

pub const DANGLING: usize = 1 << (usize::BITS - 2);

#[derive(Debug)]
pub struct Table {
    pub utable: PageMapper,
    /// Ferric Oxide: the table is a KPTI pair (see `arch::x86_64::kpti`).
    #[cfg(target_arch = "x86_64")]
    kpti: bool,
}

impl Drop for AddrSpace {
    fn drop(&mut self) {
        let mut token = unsafe { CleanLockToken::new() };
        self.inner_drop(&mut token);
        #[cfg(feature = "drop_panic")]
        {
            panic!("AddrSpace dropped");
        }
    }
}

impl Drop for Table {
    fn drop(&mut self) {
        if self.utable.is_current() {
            // TODO: Do not flush (we immediately context switch after exit(), what else is there
            // to do?). Instead, we can garbage-collect such page tables in the idle kernel context
            // before it waits for interrupts. Or maybe not, depends on what future benchmarks will
            // indicate.
            unsafe {
                RmmA::set_table(TableKind::User, super::empty_cr3());
            }
        }
        #[cfg(target_arch = "x86_64")]
        if self.kpti {
            // SAFETY: the table was switched away from above and the grants are gone.
            unsafe { crate::arch::kpti::free_user_table(self.utable.table().phys()) };
            return;
        }
        unsafe {
            deallocate_frame(Frame::containing(self.utable.table().phys()));
        }
    }
}

pub use super::fault_access::AccessMode;
use super::fault_access::{self, PtePermissions};

/// The user permissions of a present entry, as [`fault_access`] classifies them.
fn pte_permissions(flags: PageFlags<RmmA>) -> PtePermissions {
    PtePermissions {
        user: flags.has_user(),
        write: flags.has_write(),
        execute: flags.has_execute(),
    }
}

#[derive(Debug)]
pub enum PfError {
    Segv,
    Oom,
    NonfatalInternalError,
    // TODO: Handle recursion limit by mapping a zeroed page? Or forbid borrowing borrowed memory,
    // and ensure pages are mapped at grant time?
    RecursionLimitExceeded,
}

pub struct CowResult {
    /// New frame, which has been given an exclusive reference the caller can use.
    pub new_frame: Frame,

    /// Old frame. The caller must decrease its refcount if present, after it has shot down the TLB
    /// of other CPUs properly.
    pub old_frame: Option<Frame>,
}

/// Consumes an existing reference to old_frame, and then returns an exclusive frame, with refcount
/// either preinitialized to One or Shared(2) depending on initial_ref_kind. This may be the same
/// frame, or (if the refcount is modified simultaneously) a new frame whereas the old frame is
/// deallocated.
fn cow(
    old_frame: Frame,
    old_info: &PageInfo,
    initial_ref_kind: RefKind,
) -> Result<CowResult, PfError> {
    let old_refcount = old_info.refcount();
    assert!(old_refcount.is_some());

    let initial_rc = match initial_ref_kind {
        RefKind::Cow => RefCount::One,
        RefKind::Shared => RefCount::Shared(NonZeroUsize::new(2).unwrap()),
    };

    if old_refcount == Some(RefCount::One) {
        // We were lucky; the frame was already exclusively owned, so the refcount cannot be
        // modified unless we modify it. This is the special case where the old_frame returned is
        // None.

        if initial_ref_kind == RefKind::Shared {
            old_info
                .refcount
                .store(initial_rc.to_raw(), Ordering::Relaxed);
        }
        return Ok(CowResult {
            new_frame: old_frame,
            old_frame: None,
        });
    }

    let new_frame;

    if old_frame == the_zeroed_frame().0 {
        let must_be_zero = true;
        new_frame = init_frame(initial_rc, must_be_zero)?;
    } else {
        let must_be_zero = false;
        new_frame = init_frame(initial_rc, must_be_zero)?;
        unsafe {
            copy_frame_to_frame_directly(new_frame, old_frame);
        }
    };

    Ok(CowResult {
        new_frame,
        old_frame: Some(old_frame),
    })
}

/// Maps a new zeroed frame at `page` in `mapper`, whose address space `flusher` shoots down.
///
/// # Errors
///
/// [`PfError::Oom`] if no frame is free, or if a page table on `page`'s path cannot be
/// allocated. In the second case the new frame and any page tables linked for it are queued
/// on `flusher` to be freed, so a failed fault leaks nothing.
fn map_zeroed(
    mapper: &mut PageMapper,
    page: Page,
    page_flags: PageFlags<RmmA>,
    flusher: &mut impl GenericFlusher,
) -> Result<Frame, PfError> {
    let must_be_zero = true;
    let new_frame = init_frame(RefCount::One, must_be_zero)?;

    // SAFETY: the caller holds the lock of `mapper`'s address space and `page` is not mapped,
    // so no TLB holds an entry for it and the new mapping needs no flush; the tables this
    // unlinks on failure go to `flusher`, which frees them only after its shootdown.
    // TODO: huge pages?
    let mapped = unsafe {
        mapper
            .map_phys_or_unlink(
                page.start_address(),
                new_frame.base(),
                page_flags,
                &mut queue_undone_borrow(flusher),
            )
            .map(|flush| flush.ignore())
    };
    if mapped.is_none() {
        // Nothing maps the frame; dropping its only reference frees it.
        flusher.queue(Some(page), new_frame, None, TlbShootdownActions::FREE);
        return Err(PfError::Oom);
    }

    Ok(new_frame)
}

pub unsafe fn copy_frame_to_frame_directly(dst: Frame, src: Frame) {
    // Optimized exact-page-size copy function?

    // TODO: For new frames, when the kernel's linear phys=>virt mappings are 4k, this is almost
    // guaranteed to cause either one (or two) TLB misses.

    let dst = RmmA::phys_to_virt(dst.base()).data() as *mut u8;
    let src = RmmA::phys_to_virt(src.base()).data() as *const u8;

    unsafe {
        dst.copy_from_nonoverlapping(src, PAGE_SIZE);
    }
}

pub fn try_correcting_page_tables(
    faulting_page: Page,
    access: AccessMode,
    token: &mut CleanLockToken,
) -> Result<(), PfError> {
    let Ok(addr_space) = AddrSpace::current() else {
        crate::debug!("User page fault without address space being set.");
        return Err(PfError::Segv);
    };

    let mut lock_token = token.token();
    let addr_space_lock = addr_space.acquire_write(lock_token.downgrade());

    let (_, flush, _) = correct_inner(&addr_space, addr_space_lock, faulting_page, access, 0)?;

    crate::tlb_stats::flush_page(flush);

    Ok(())
}

// TODO: maybe refactor the return type into a struct/typedef?
#[expect(clippy::type_complexity)]
/// XXX: This require passing L5 addr_space_guard.
/// Caller must ensure there's no other lock being held at this point.
/// Caller also need to provide clean token for the new AddrSpace.
fn correct_inner<'l>(
    addr_space_lock: &'l Arc<AddrSpaceWrapper>,
    mut addr_space: RwLockWriteGuard<'l, L5, AddrSpace>,
    faulting_page: Page,
    access: AccessMode,
    recursion_level: u32,
) -> Result<(Frame, PageFlush<RmmA>, RwLockWriteGuard<'l, L5, AddrSpace>), PfError> {
    let mut flusher = Flusher::with_cpu_set(&addr_space_lock.used_by);

    let Some((grant_base, grant_info)) = addr_space.grants.contains(faulting_page) else {
        crate::debug!("Lacks grant");
        return Err(PfError::Segv);
    };

    let pages_from_grant_start = faulting_page.offset_from(grant_base);

    let grant_flags = grant_info.flags();
    // PROT_NONE (see `user_accessible`): no access is ever allowed, so don't map anything.
    if !grant_flags.has_user() {
        return Err(PfError::Segv);
    }
    match access {
        // TODO: has_read
        AccessMode::Read => (),

        AccessMode::Write if !grant_flags.has_write() => {
            crate::debug!("Write, but grant was not PROT_WRITE.");
            return Err(PfError::Segv);
        }
        AccessMode::InstrFetch if !grant_flags.has_execute() => {
            crate::debug!("Instuction fetch, but grant was not PROT_EXEC.");
            return Err(PfError::Segv);
        }

        _ => (),
    }

    let present = addr_space
        .table
        .utable
        .translate(faulting_page.start_address());

    // The entry may already permit the access: another CPU corrected it while this one waited for
    // the lock, or this CPU still caches an older translation. Asking the provider again would
    // take a second page reference (`External`) or send another fmap request (`FmapBorrowed`),
    // so only the local translation is invalidated.
    if fault_access::is_spurious(access, present.map(|(_, flags)| pte_permissions(flags)))
        && let Some((phys, _)) = present
    {
        drop(flusher);
        return Ok((
            Frame::containing(phys),
            PageFlush::new(faulting_page.start_address()),
            addr_space,
        ));
    }

    // By now, the memory at the faulting page is actually valid, but simply not yet mapped, either
    // at all, or with the required flags.

    let faulting_frame_opt = present.map(|(phys, _page_flags)| Frame::containing(phys));
    let faulting_pageinfo_opt = faulting_frame_opt.map(|frame| (frame, get_page_info(frame)));

    // TODO: Aligned readahead? AMD Zen3+ CPUs can smash 4 4k pages that are 16k-aligned, into a
    // single TLB entry, thus emulating 16k pages albeit with higher page table overhead. With the
    // correct madvise information, allocating 4 contiguous pages and mapping them together, might
    // be a useful future optimization.
    //
    // TODO: Readahead backwards, i.e. MAP_GROWSDOWN.

    let mut allow_writable = true;
    // Whether `frame` carries a reference taken for this mapping alone, which a failed mapping
    // must give back. Other frames are already mapped here or not reference counted.
    let mut frame_ref_taken = false;

    let frame = match grant_info.provider {
        Provider::Allocated { .. } | Provider::AllocatedShared { .. }
            if access == AccessMode::Write =>
        {
            match faulting_pageinfo_opt {
                Some((_, None)) => unreachable!("allocated page needs frame to be valid"),
                Some((frame, Some(info))) => {
                    if info.allows_writable() {
                        frame
                    } else {
                        let result = cow(frame, info, RefKind::Cow)?;
                        if let Some(old_frame) = result.old_frame {
                            flusher.queue(
                                Some(faulting_page),
                                old_frame,
                                None,
                                TlbShootdownActions::FREE,
                            );
                        }
                        result.new_frame
                    }
                }
                _ => map_zeroed(
                    &mut addr_space.table.utable,
                    faulting_page,
                    grant_flags,
                    &mut flusher,
                )?,
            }
        }

        Provider::Allocated { .. } | Provider::AllocatedShared { .. } => {
            match faulting_pageinfo_opt {
                Some((_, None)) => unreachable!("allocated page needs frame to be valid"),

                // The entry is present but lacks a permission the grant allows; spurious faults
                // returned above.
                Some((frame, Some(page_info))) => {
                    // Keep in mind that allow_writable must always be true if this code is reached
                    // for AllocatedShared, since shared pages cannot be mapped lazily (without
                    // using AddrSpace backrefs).
                    allow_writable = page_info.allows_writable();

                    frame
                }

                None => {
                    // TODO: the zeroed page first, readonly?
                    map_zeroed(
                        &mut addr_space.table.utable,
                        faulting_page,
                        grant_flags,
                        &mut flusher,
                    )?
                }
            }
        }
        Provider::PhysBorrowed { base } => base.next_by(pages_from_grant_start),
        // The page already holds the reference taken when it was mapped, and only lacks a
        // permission `Grant::remap` left to be added here (a write after `mprotect`). Borrowing
        // the source page again would leak a second reference.
        Provider::External { .. } if let Some((frame, page_info)) = faulting_pageinfo_opt => {
            allow_writable = page_info.is_none_or(PageInfo::allows_writable);
            frame
        }
        Provider::External {
            address_space: ref foreign_address_space,
            src_base,
            ..
        } => {
            let foreign_address_space = Arc::clone(foreign_address_space);

            if Arc::ptr_eq(addr_space_lock, &foreign_address_space) {
                return Err(PfError::NonfatalInternalError);
            }

            // XXX: This is cheating, but guaranteed from Arc::ptr_eq above we won't deadlock
            let mut free_token = unsafe { CleanLockToken::new() };
            let mut guard = foreign_address_space.acquire_upgradeable_read(free_token.downgrade());
            let src_page = src_base.next_by(pages_from_grant_start);

            match guard.grants.contains(src_page) {
                Some(_) => {
                    let src_frame = match guard.table.utable.translate(src_page.start_address()) {
                        Some((phys, _)) => Frame::containing(phys),
                        _ => {
                            // Grant was valid (TODO check), but we need to correct the underlying page.
                            // TODO: Access mode

                            // TODO: Reasonable maximum?
                            let new_recursion_level = recursion_level
                                .checked_add(1)
                                .filter(|new_lvl| *new_lvl < 16)
                                .ok_or(PfError::RecursionLimitExceeded)?;

                            let guard_token = guard.into_token();
                            let addr_space_guard_token = addr_space.into_token();
                            drop(flusher);

                            // FIXME: Can this result in invalid address space state?
                            let ext_addrspace = &foreign_address_space;
                            let mut free_token = unsafe { CleanLockToken::new() };
                            let (frame, _, _) = {
                                let g = ext_addrspace.acquire_write(free_token.downgrade());
                                correct_inner(
                                    ext_addrspace,
                                    g,
                                    src_page,
                                    AccessMode::Read,
                                    new_recursion_level,
                                )?
                            };

                            // SAFETY: Caller guarantees addr_space_guard is coming from this addr_space_lock
                            addr_space =
                                unsafe { addr_space_lock.acquire_rewrite(addr_space_guard_token) };
                            flusher = Flusher::with_cpu_set(&addr_space_lock.used_by);

                            // SAFETY: We guarantee that guard is coming from foreign_address_space
                            guard = unsafe {
                                foreign_address_space.acquire_reupgradeable_read(guard_token)
                            };

                            frame
                        }
                    };

                    let info =
                        get_page_info(src_frame).expect("all allocated frames need a PageInfo");

                    match info.add_ref(RefKind::Shared) {
                        Ok(()) => {
                            frame_ref_taken = true;
                            src_frame
                        }
                        Err(AddRefError::CowToShared) => {
                            let CowResult {
                                new_frame,
                                old_frame,
                            } = cow(src_frame, info, RefKind::Shared)?;

                            if let Some(old_frame) = old_frame {
                                // The frame is mapped in the foreign address space, not this
                                // one, so there is no page here to name: keep the full flush.
                                flusher.queue(None, old_frame, None, TlbShootdownActions::FREE);
                                flusher.flush();
                            }

                            let mut guard = RwLockUpgradableGuard::upgrade(guard);

                            // TODO: flusher
                            unsafe {
                                guard
                                    .table
                                    .utable
                                    .remap_with_full(src_page.start_address(), |_, f| {
                                        Some((new_frame.base(), f))
                                    });
                            }

                            // `cow` gave the new frame a reference for this mapping.
                            frame_ref_taken = true;
                            new_frame
                        }
                        Err(AddRefError::SharedToCow) => unreachable!(),
                        Err(AddRefError::RcOverflow) => return Err(PfError::Oom),
                    }
                }
                _ => {
                    // Grant did not exist, but we did own a Provider::External mapping, and cannot
                    // simply let the current context fail. TODO: But all borrowed memory shouldn't
                    // really be lazy though? TODO: Should a grant be created?

                    let mut guard = RwLockUpgradableGuard::upgrade(guard);

                    // TODO: Should this be called?
                    crate::warn!("Mapped zero page since grant didn't exist");
                    let mut foreign_flusher = Flusher::with_cpu_set(&foreign_address_space.used_by);
                    map_zeroed(
                        &mut guard.table.utable,
                        src_page,
                        grant_flags,
                        &mut foreign_flusher,
                    )?
                }
            }
        }
        // TODO: NonfatalInternalError if !MAP_LAZY and this page fault occurs.
        Provider::FmapBorrowed { ref file_ref, .. } => {
            let file_ref = file_ref.clone();
            let flags = map_flags(grant_info.flags());
            drop(flusher);
            let addr_space_guard_token = addr_space.into_token();

            // XXX: This is cheating, but guaranteed we won't deadlock because we've dropped addr_space_guard
            let mut token = unsafe { CleanLockToken::new() };

            let (scheme_res, scheme_number) = {
                let desc = &file_ref.description.read(token.token());
                (desc.scheme_ref.upgrade(), desc.number)
            };
            let user_inner = scheme_res
                .ok()
                .and_then(|s| {
                    if let KernelSchemes::User(user) = s {
                        Some(user.inner)
                    } else {
                        None
                    }
                })
                .ok_or(PfError::Segv)?;

            let offset = file_ref.base_offset as u64 + (pages_from_grant_start * PAGE_SIZE) as u64;
            let context_lock = Arc::clone(&crate::context::current());
            // Request dispatch and the provider may race; both park and reply
            // transitions are serialized by the context write lock (#202).
            context_lock.write(token.token()).fmap_ret.begin();
            if user_inner
                .request_fmap(scheme_number, offset, 1, flags, &mut token)
                .is_err()
            {
                let _ = context_lock.write(token.token()).fmap_ret.take();
                return Err(PfError::Segv);
            }

            // The fault blocks on the scheme: release the per-CPU current-context borrow
            // before switching, while keeping this context alive until the reply arrives.
            let blocked = {
                let mut context = context_lock.write(token.token());
                if context.fmap_ret.park() {
                    context.hard_block(HardBlockedReason::AwaitingMmap { file_ref });
                    true
                } else {
                    false
                }
            };
            if blocked {
                super::switch(super::ScheduleReason::Block, &mut token);
            }

            let frame = context_lock
                .write(token.token())
                .fmap_ret
                .take()
                .ok_or(PfError::NonfatalInternalError)?;

            // SAFETY: Caller guarantees addr_space_guard is coming from this addr_space_lock
            addr_space = unsafe { addr_space_lock.acquire_rewrite(addr_space_guard_token) };
            flusher = Flusher::with_cpu_set(&addr_space_lock.used_by);

            crate::info!("Got frame {:?} from external fmap", frame);

            frame
        }
    };

    let new_flags = grant_flags.write(grant_flags.has_write() && allow_writable);
    // SAFETY: `addr_space` is locked for writing and the grant covers `faulting_page`; the
    // tables this unlinks on failure go to `flusher`, which frees them only after its shootdown.
    // TODO: huge pages?
    let mapped = unsafe {
        addr_space.table.utable.map_phys_or_unlink(
            faulting_page.start_address(),
            frame.base(),
            new_flags,
            &mut queue_undone_borrow(&mut flusher),
        )
    };
    let Some(flush) = mapped else {
        if frame_ref_taken {
            flusher.queue(Some(faulting_page), frame, None, TlbShootdownActions::FREE);
        }
        return Err(PfError::Oom);
    };

    drop(flusher);
    Ok((frame, flush, addr_space))
}

#[derive(Debug)]
pub enum MmapMode {
    Cow,
    Shared,
}

pub struct BorrowedFmapSource<'a> {
    pub src_base: Page,
    pub mode: MmapMode,
    // TODO: There should be a method that obtains the lock from the guard.
    pub addr_space_lock: &'a Arc<AddrSpaceWrapper>,
    pub addr_space_guard: RwLockWriteGuard<'a, L5, AddrSpace>,
}

pub fn handle_notify_files(notify_files: UnmapVec, token: &mut CleanLockToken) {
    for file in notify_files {
        let _ = file.unmap(token);
    }
}

pub enum CopyMappingsMode {
    Owned {
        cow_file_ref: Option<GrantFileRef>,
        cow_lease: Option<Arc<FmapLease>>,
    },
    Borrowed,
    FmapBorrowed {
        file_ref: GrantFileRef,
        lease: Option<Arc<FmapLease>>,
    },
}

// TODO: Check if polymorphism is worth it in terms of code size performance penalty vs optimized
// away checks.
pub trait GenericFlusher {
    // TODO: Don't require a frame unless FREE
    /// Queues `actions` for `page` (`phys_contiguous_count` pages from it, if given), which maps
    /// `frame`. `page` is `None` when the caller cannot name the page in this address space; a
    /// `Flusher` then flushes the whole TLB.
    fn queue(
        &mut self,
        page: Option<Page>,
        frame: Frame,
        phys_contiguous_count: Option<NonZeroUsize>,
        actions: TlbShootdownActions,
    );
}
/// Returns a callback for [`rmm::PageMapper::unmap_phys_deferring_tables`] that queues each
/// emptied page-table frame on `flusher`, so it is freed only after the shootdown.
fn queue_table_free(flusher: &mut impl GenericFlusher) -> impl FnMut(PhysicalAddress) + '_ {
    move |table| {
        // No page: the round then flushes whole TLBs, paging-structure caches included, on
        // every architecture, instead of relying on per-address invalidation to reach them.
        flusher.queue(
            None,
            Frame::containing(table),
            None,
            TlbShootdownActions::FREE_TABLE,
        )
    }
}
/// Returns a callback for [`rmm::PageMapper::map_span_or_none`] that queues what its undo
/// removes on `flusher`: each page as MOVE, since its frame still belongs to the source, and
/// each emptied page table as FREE_TABLE.
fn queue_undone_move(flusher: &mut impl GenericFlusher) -> impl FnMut(Unmapped) + '_ {
    move |unmapped| match unmapped {
        Unmapped::Page(phys) => flusher.queue(
            None,
            Frame::containing(phys),
            None,
            TlbShootdownActions::MOVE,
        ),
        Unmapped::Table(table) => flusher.queue(
            None,
            Frame::containing(table),
            None,
            TlbShootdownActions::FREE_TABLE,
        ),
    }
}
/// Returns a callback for [`rmm::PageMapper::unmap_span_deferring_tables`] that queues what
/// [`Grant::borrow_fmap`]'s undo removes on `flusher`: each page as FREE, which drops the
/// reference the borrow took, and each emptied page table as FREE_TABLE.
fn queue_undone_borrow(flusher: &mut impl GenericFlusher) -> impl FnMut(Unmapped) + '_ {
    move |unmapped| match unmapped {
        Unmapped::Page(phys) => flusher.queue(
            None,
            Frame::containing(phys),
            None,
            TlbShootdownActions::FREE,
        ),
        Unmapped::Table(table) => flusher.queue(
            None,
            Frame::containing(table),
            None,
            TlbShootdownActions::FREE_TABLE,
        ),
    }
}
/// Applies actions immediately, for address spaces that no CPU has loaded (such as one being
/// dropped), where there is nothing to shoot down.
pub struct NopFlusher;
impl GenericFlusher for NopFlusher {
    fn queue(
        &mut self,
        _page: Option<Page>,
        frame: Frame,
        phys_contiguous_count: Option<NonZeroUsize>,
        actions: TlbShootdownActions,
    ) {
        if actions.contains(TlbShootdownActions::FREE_TABLE) {
            // No CPU has this address space loaded, so none can still walk through the table.
            free_table_frame(frame);
        } else if actions.contains(TlbShootdownActions::FREE) {
            handle_free_action(frame, phys_contiguous_count);
        }
    }
}
fn handle_free_action(base: Frame, phys_contiguous_count: Option<NonZeroUsize>) {
    if let Some(count) = phys_contiguous_count {
        let count = count.get();
        let mut all_unreferenced = true;

        for i in 0..count {
            let new_rc = get_page_info(base.next_by(i))
                .expect("phys_contiguous frames all need PageInfos")
                .remove_ref();
            if new_rc.is_some() {
                all_unreferenced = false;
            }
        }

        if all_unreferenced {
            unsafe { deallocate_contiguous(base, count) };
        } else {
            for i in 0..count {
                let frame = base.next_by(i);
                let info = get_page_info(frame).expect("phys_contiguous frames all need PageInfos");
                if info.refcount().is_none() {
                    unsafe { deallocate_frame(frame) };
                }
            }
        }
    } else {
        let Some(info) = get_page_info(base) else {
            return;
        };
        if info.remove_ref().is_none() {
            unsafe {
                deallocate_frame(base);
            }
        }
    }
}
#[derive(Debug)]
struct FlusherState {
    // TODO: what capacity?
    pagequeue: ArrayVec<PageQueueEntry, 32>,
    dirty: bool,
    /// The pages this round invalidates, locally and on every other CPU in `active_cpus`.
    invalidation: TlbInvalidation,
}

#[derive(Debug)]
enum PageQueueEntry {
    Free {
        base: Frame,
        phys_contiguous_count: Option<NonZeroUsize>,
    },
    /// A page-table frame emptied by an unmap. Other CPUs' paging-structure caches may still
    /// point at it, so the shootdown before it is freed must invalidate those caches too, not
    /// only the TLB entries for the unmapped pages.
    FreeTable(Frame),
    Other {
        actions: TlbShootdownActions,
        //page: Page,
    },
}

#[derive(Debug)]
pub struct Flusher<'a> {
    active_cpus: &'a LogicalCpuSet,
    state: FlusherState,
}

impl<'a> Flusher<'a> {
    fn with_cpu_set(set: &'a LogicalCpuSet) -> Self {
        Self {
            active_cpus: set,
            state: FlusherState {
                pagequeue: ArrayVec::new(),
                dirty: false,
                invalidation: TlbInvalidation::new(),
            },
        }
    }
    // NOTE: Lock must be held, which must be guaranteed by the caller.
    pub fn flush(&mut self) {
        let pages = core::mem::take(&mut self.state.pagequeue);
        let mut invalidation = core::mem::take(&mut self.state.invalidation);

        #[expect(clippy::bool_comparison)]
        if pages.is_empty() && core::mem::replace(&mut self.state.dirty, false) == false {
            return;
        }
        if invalidation.is_empty() {
            invalidation.set_all();
        }

        // Keeps the page-table writes before the reads of `active_cpus` below (a store-load
        // order, which x86 does not keep by itself), so a CPU that set its bit before this
        // round's reads is asked. One that sets it later loads the table afterwards. Before
        // issue #264 the `SeqCst` reset of the shared acknowledgement counter did this.
        core::sync::atomic::fence(Ordering::SeqCst);

        // Issue #264: wait for each CPU this round asked, for its handling of this round's
        // request, and for nothing else. A CPU that leaves the address space meanwhile still
        // has to take its mailbox and invalidate before its acknowledgement counts.
        let mut acks = TlbAcks::new();
        let mut affected_cpu_count: u32 = 0;
        let current_cpu_id = crate::cpu_id();

        for cpu_id in self.active_cpus.iter() {
            if cpu_id == current_cpu_id {
                continue;
            }
            let Some(ack) = crate::percpu::request_tlb_shootdown(cpu_id, &invalidation) else {
                continue;
            };
            crate::percpu::expect_tlb_ack(&mut acks, cpu_id, ack);
            affected_cpu_count = affected_cpu_count.saturating_add(1);
        }

        let local = self.active_cpus.contains(current_cpu_id);
        if local {
            invalidation.invalidate(crate::percpu::invalidate_tlb_page, || {
                rmm::PageFlushAll::<RmmA>::new().flush()
            });
        }
        // Ferric Oxide: the shootdown's wait for acknowledgements (`tlb_stats`, mm.tlb_flush).
        let waited = (affected_cpu_count > 0).then(crate::tlb_stats::Stopwatch::start);

        crate::percpu::wait_for_tlb_acks(&mut acks);
        let wait_cycles = waited.map_or(0, crate::tlb_stats::Stopwatch::elapsed);
        let local_flush = match (local, invalidation.is_all()) {
            (false, _) => crate::tlb_stats::LocalFlush::None,
            (true, false) => crate::tlb_stats::LocalFlush::Pages,
            (true, true) => crate::tlb_stats::LocalFlush::Full,
        };
        crate::tlb_stats::flush_batch(affected_cpu_count, pages.len(), local_flush, wait_cycles);

        for entry in pages {
            match entry {
                PageQueueEntry::Free {
                    base,
                    phys_contiguous_count,
                } => {
                    handle_free_action(base, phys_contiguous_count);
                }
                PageQueueEntry::FreeTable(frame) => {
                    // Every CPU that had this address space loaded has now invalidated its TLB
                    // and paging-structure caches.
                    free_table_frame(frame);
                }
                PageQueueEntry::Other { actions } => {
                    // `invalidation` covered the page above.
                    let _ = actions;
                }
            }
        }
    }
}
impl GenericFlusher for Flusher<'_> {
    fn queue(
        &mut self,
        page: Option<Page>,
        frame: Frame,
        phys_contiguous_count: Option<NonZeroUsize>,
        actions: TlbShootdownActions,
    ) {
        // A mapping that only fills a previously non-present PTE needs no invalidation on x86:
        // TLBs and paging-structure caches never hold entries built from a PTE whose P flag is 0
        // (Intel SDM Vol. 3A 4.10.2.3, 4.10.3.1 and 4.10.4.3; AMD APM Vol. 2 5.5), so no CPU,
        // local or remote, can hold a stale translation for the page. Skipping it here avoids a
        // shootdown round per user-scheme capture and per anonymous mmap. Every NEW_MAPPING
        // caller maps into a span with no present PTE (a fresh span from `AddrSpace::mmap`, after
        // `MAP_FIXED` has unmapped and flushed the old one, or a page `translate` just found
        // unmapped), and queues remaps and frees with their own actions.
        //
        // Elsewhere a remote CPU can still fault on the new page: AArch64 does not cache invalid
        // descriptors either, but without a DSB and a context synchronization on the other PEs a
        // walk can still see the old invalid entry; RISC-V lets harts cache invalid PTEs until an
        // SFENCE.VMA. `correct_inner` resolves such a spurious fault with a local invalidation
        // for every grant provider (see `context::fault_access`), so these architectures could
        // drop the shootdown as well; they keep it until that is validated on hardware.
        let new_mapping = actions.contains(TlbShootdownActions::NEW_MAPPING);
        let actions = actions & !TlbShootdownActions::NEW_MAPPING;
        if cfg!(any(target_arch = "x86", target_arch = "x86_64"))
            && new_mapping
            && actions.is_empty()
        {
            return;
        }

        let entry = if actions.contains(TlbShootdownActions::FREE_TABLE) {
            PageQueueEntry::FreeTable(frame)
        } else if actions.contains(TlbShootdownActions::FREE) {
            PageQueueEntry::Free {
                base: frame,
                phys_contiguous_count,
            }
        } else {
            PageQueueEntry::Other { actions }
        };
        self.state.dirty = true;

        if self.state.pagequeue.is_full() {
            self.flush();
        }
        self.state.pagequeue.push(entry);

        // RISC-V: `sfence.vma` with an address orders only the leaf PTEs for it, and an unmap
        // can free the page tables above them (`unmap_parents`), so it keeps the full flush. The
        // x86 `invlpg` and `INVPCID` individual-address, and the AArch64 `TLBI VAAE1IS`, also
        // drop the cached upper-level entries.
        match page {
            Some(page) if !cfg!(target_arch = "riscv64") => self.state.invalidation.add(
                page.start_address().data() / PAGE_SIZE,
                phys_contiguous_count.map_or(1, NonZeroUsize::get),
            ),
            _ => self.state.invalidation.set_all(),
        }
    }
}
impl Drop for Flusher<'_> {
    fn drop(&mut self) {
        self.flush();
    }
}
bitflags::bitflags! {
    #[derive(Debug)]
    pub struct TlbShootdownActions: usize {
        /// Delay the deallocation of one or more contiguous frames.
        const FREE = 1;

        /// Revoke read access from a page.
        const REVOKE_READ = 1 << 1;
        /// Revoke write access from a page.
        const REVOKE_WRITE = 1 << 2;
        /// Revoke execute access from a page.
        const REVOKE_EXEC = 1 << 3;

        /// Unmap a page from one address space without deallocating it.
        const MOVE = 1 << 4;

        /// Delay the deallocation of a page-table frame that an unmap emptied. Unlike FREE, the
        /// frame has no PageInfo reference count; it goes straight back to the allocator. Always
        /// forces a shootdown round, which must also invalidate paging-structure caches.
        const FREE_TABLE = 1 << 5;

        /// Add a new mapping where no present PTE was. `Flusher` skips the shootdown for it on
        /// x86, which never caches not-present entries; other architectures still flush.
        const NEW_MAPPING = 1 << 31;
    }
}
impl TlbShootdownActions {
    pub fn change_of_flags(old: PageFlags<RmmA>, new: PageFlags<RmmA>) -> Self {
        let mut this = Self::empty();
        this.set(Self::REVOKE_READ, old.has_user() && !new.has_user());
        this.set(Self::REVOKE_WRITE, old.has_write() && !new.has_write());
        this.set(Self::REVOKE_EXEC, old.has_execute() && !new.has_execute());
        this
    }
}
