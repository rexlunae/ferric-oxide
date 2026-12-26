//! Ferric Oxide: mapping frames the kernel owns into a process, for kernel schemes that share
//! memory with user space as a protocol (`kernel.ring` rings, `kernel.trace` trace rings).

use alloc::{sync::Arc, vec::Vec};
use core::num::NonZeroUsize;

use syscall::{
    error::{Error, Result, EINVAL, ENOMEM},
    flag::MapFlags,
};

use crate::{
    context::memory::{handle_notify_files, AddrSpaceWrapper, Flusher, Grant, PageSpan},
    memory::{Frame, Page, PageFlags, PageMapper, RaiiFrame, RmmA},
    sync::CleanLockToken,
};

/// Maps `frames` into `space`, anywhere, with protection `prot`, as one shared grant the
/// process may unmap, and returns its address. The grant holds its own references to the
/// frames, so they outlive the owner while mapped. A grant mapped without `PROT_WRITE` cannot
/// be given it later (`mprotect` only narrows a shared grant).
///
/// # Errors
///
/// `EINVAL` when `frames` is empty, `ENOMEM` when the address space or its page tables have no
/// room.
pub fn map_frames(
    space: &Arc<AddrSpaceWrapper>,
    frames: &[RaiiFrame],
    prot: MapFlags,
    token: &mut CleanLockToken,
) -> Result<usize> {
    let frames: Vec<Frame> = frames.iter().map(RaiiFrame::get).collect();
    let count = NonZeroUsize::new(frames.len()).ok_or(Error::new(EINVAL))?;
    map_span(
        space,
        count,
        prot | MapFlags::MAP_SHARED,
        token,
        |base, flags, mapper, flusher| {
            let is_pinned = false;
            Grant::allocated_shared(&frames, base, flags, mapper, flusher, is_pinned)
        },
    )
}

/// Maps the physical page run `phys` of `pages` pages into `space`, anywhere, as one shared
/// grant the process may unmap, and returns its address. The pages are borrowed: they stay
/// owned by the reserved region they come from, so the grant takes no frame references and
/// must not be writable or executable. The pages must not be frame-allocator frames.
///
/// # Errors
///
/// `EINVAL` when `pages` is zero, `EACCES` when `prot` has `PROT_WRITE` or `PROT_EXEC`,
/// `EPERM` when a page is an allocator frame, and `ENOMEM` when the address space or its page
/// tables have no room.
#[cfg(feature = "trace_host")]
pub fn map_physical_frames(
    space: &Arc<AddrSpaceWrapper>,
    phys: Frame,
    pages: usize,
    prot: MapFlags,
    token: &mut CleanLockToken,
) -> Result<usize> {
    let count = NonZeroUsize::new(pages).ok_or(Error::new(EINVAL))?;
    if prot.intersects(MapFlags::PROT_WRITE | MapFlags::PROT_EXEC) {
        return Err(Error::new(syscall::error::EACCES));
    }
    map_span(
        space,
        count,
        prot | MapFlags::MAP_SHARED,
        token,
        |base, flags, mapper, flusher| {
            Grant::physmap_eager(
                phys,
                PageSpan::new(base, count.get()),
                flags,
                mapper,
                flusher,
            )
        },
    )
}

/// Maps `count` pages into `space` with `flags`, using `map` to build the grant, and returns
/// the mapping address. If the page tables run out part way, the part mapped is unmapped
/// again.
fn map_span(
    space: &Arc<AddrSpaceWrapper>,
    count: NonZeroUsize,
    flags: MapFlags,
    token: &mut CleanLockToken,
    map: impl FnOnce(Page, PageFlags<RmmA>, &mut PageMapper, &mut Flusher) -> Result<Grant>,
) -> Result<usize> {
    let span = {
        let mut lock_token = token.token();
        let mut guard = space.acquire_write(lock_token.downgrade());
        let base = guard.mmap(space, None, count, flags, None, map)?;
        let pages = guard
            .grants
            .contains(base)
            .map_or(0, |(_, info)| info.page_count());
        PageSpan::new(base, pages)
    };
    if span.count == count.get() {
        return Ok(span.base.start_address().data());
    }
    // The page tables ran out part way: undo the part that was mapped.
    let notify = space.munmap(span, false, token)?;
    handle_notify_files(notify, token);
    Err(Error::new(ENOMEM))
}
