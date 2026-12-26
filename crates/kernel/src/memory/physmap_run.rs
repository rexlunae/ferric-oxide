//! Ferric Oxide: installing a borrowed physical page run into a page table.
//!
//! A `PhysBorrowed` grant maps pages that belong to a reserved physical region. The lazy
//! `Grant::physmap` path (`memory` scheme, fork) installs at most a bounded prefix and leaves
//! the rest for demand faults. The eager `Grant::physmap_eager` path (`kernel.trace`
//! host-ring mappings) must install every page or fail: a reader that reaches a page with no
//! page table may have no memory left to allocate one. This module performs the page-table
//! mapping and rollback so both paths share it, and `crates/kernel/tests` exercises the
//! failure path on the host.

use rmm::{
    Arch, FrameAllocator, MapSpanError, PageFlags, PageMapper, PhysicalAddress, Unmapped,
    VirtualAddress,
};

/// Receives what a physical-run installation queues for the caller's TLB flusher.
pub(crate) trait RunFlush {
    /// Queues the new mapping of page `index`, which was installed.
    fn new_mapping(&mut self, index: usize);

    /// Queues what mapping or undo removed: a page mapping or an emptied page table.
    fn unmapped(&mut self, unmapped: Unmapped);
}

/// A physical page run to install into an address space.
pub(crate) struct Run {
    /// The address-space span's first page.
    pub(crate) virt: VirtualAddress,
    /// The borrowed physical run's first frame.
    pub(crate) phys: PhysicalAddress,
    /// The number of pages in the run.
    pub(crate) pages: usize,
    /// The most pages the lazy path installs eagerly.
    pub(crate) limit: usize,
    /// Whether a missing page table undoes the install and fails the run.
    pub(crate) all_or_nothing: bool,
}

/// Maps the run's pages with `flags`, through `flush`.
///
/// Stops at the first page whose page table cannot be allocated. With `all_or_nothing` set,
/// that failure first undoes every page and newly linked page table installed so far and
/// returns the error; without it, the pages installed before the failure remain and the
/// function returns their count for the caller to leave as a lazy tail.
///
/// # Errors
///
/// [`MapSpanError`] with the index of the page that could not be installed, when
/// `all_or_nothing` is set.
pub(crate) fn map_run<A: Arch, F: FrameAllocator>(
    mapper: &mut PageMapper<A, F>,
    run: Run,
    flags: PageFlags<A>,
    flush: &mut impl RunFlush,
) -> Result<usize, MapSpanError> {
    let Run {
        virt,
        phys,
        pages,
        limit,
        all_or_nothing,
    } = run;
    let eager_limit = if all_or_nothing {
        pages
    } else if limit < pages {
        limit
    } else {
        pages
    };
    let base = virt;
    let mut virt = virt;
    let mut phys = phys;
    let mut installed = 0usize;
    // SAFETY: the caller owns `mapper`'s address space and passes a fresh span, so no page of
    // it is mapped beforehand. The tables this links are reported through `flush.unmapped`;
    // `flush` queues every removed page and page table for a shootdown before it frees them.
    let failed = unsafe {
        let mut failed = false;
        for index in 0..eager_limit {
            let Some(result) = mapper
                .map_phys_or_unlink(virt, phys, flags, &mut |unmapped| flush.unmapped(unmapped))
            else {
                failed = true;
                break;
            };
            result.ignore();
            flush.new_mapping(index);
            installed = installed.saturating_add(1);
            virt = virt.add(A::PAGE_SIZE);
            phys = phys.add(A::PAGE_SIZE);
        }
        if failed && all_or_nothing {
            mapper.unmap_span_deferring_tables(base, installed, &mut |unmapped| {
                flush.unmapped(unmapped)
            });
        }
        failed
    };
    if failed && all_or_nothing {
        return Err(MapSpanError { page: installed });
    }
    Ok(installed)
}
