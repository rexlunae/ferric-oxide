//! Ferric Oxide: shared-mode page borrowing for `Grant::borrow_fmap`.
//!
//! When a scheme shares a span of its own address space with a client (`MmapMode::Shared`), any
//! source page held copy-on-write cannot take a shared reference directly
//! (`AddRefError::CowToShared`). The kernel copies it into a new shared frame, remaps the source
//! page-table entry to that frame, queues both the source page's TLB invalidation and the old CoW
//! frame's deferred release on the source address space's flusher, and flushes that flusher while
//! the source address-space lock is still held: before any mid-loop source fault-in that may drop
//! the lock, on every error return where the lock is still held, and before returning the new
//! grant.
//!
//! Keeping this page loop and its shootdown/release ordering free of kernel-only globals lets
//! `crates/kernel/tests` exercise the production path directly against emulated page tables and
//! the real `memory/tlb.rs` shootdown mailbox on the host.

use rmm::{Arch, FrameAllocator, PageFlags, PageMapper, PhysicalAddress, Unmapped, VirtualAddress};
use syscall::error::{Error, EIO, ENOMEM};

/// Consumes `dirty` and returns whether a `Flusher::flush` call has work to perform.
///
/// Clears `*dirty` unconditionally before checking `queue_empty` so flushing a non-empty batch
/// leaves the flusher clean. Subsequent flushes with no intervening queued entries (such as
/// `Flusher::drop` after an explicit `flush_src`, or a pre-fault-in flush followed by `EIO`)
/// therefore observe an empty queue and a clean `dirty` flag and return without issuing a
/// redundant `TlbInvalidation::set_all()` shootdown.
pub(crate) fn consume_flusher_dirty(queue_empty: bool, dirty: &mut bool) -> bool {
    let was_dirty = core::mem::replace(dirty, false);
    !queue_empty || was_dirty
}

/// Result of acquiring a shared reference to a translated source frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SharedRef {
    /// The frame accepted a shared reference directly (or is untracked device memory) and needs no
    /// source remap or source shootdown.
    Reused(PhysicalAddress),
    /// The frame was held copy-on-write (`AddRefError::CowToShared`) and was broken into
    /// `new_frame`. The source page must be remapped to `new_frame`, its translation shot down on
    /// every CPU using the source address space, and `old_frame` (when present) released only
    /// after that shootdown completes.
    CowRemapped {
        /// The shared frame (`RefCount::Shared(2)`) to map into both source and destination.
        new_frame: PhysicalAddress,
        /// The replaced CoW frame whose reference must be dropped after the source shootdown, or
        /// `None` if the frame was already exclusively owned and upgraded in place.
        old_frame: Option<PhysicalAddress>,
    },
    /// Out of memory: copying the CoW frame failed or the page reference count would overflow.
    OutOfMemory,
}

/// Source and destination operations driven by [`borrow_shared_pages`].
///
/// The caller keeps the source address space's write lock held throughout [`borrow_shared_pages`],
/// except inside [`Self::fault_in_src`], which may temporarily release it (and consumes it on
/// failure). [`borrow_shared_pages`] therefore calls [`Self::flush_src`] before every
/// [`Self::fault_in_src`] and again before returning whenever the source lock is still held.
pub(crate) trait BorrowFmapOps<A: Arch, SrcF: FrameAllocator> {
    /// Returns the source address space's page mapper (valid while the source lock is held).
    fn src_mapper(&mut self) -> &mut PageMapper<A, SrcF>;

    /// Faults in missing source page `index` for reading, returning its physical frame base.
    ///
    /// # Errors
    ///
    /// Returns `Err(())` when the source page cannot be faulted in; [`borrow_shared_pages`] turns
    /// that into `EIO`.
    fn fault_in_src(&mut self, index: usize) -> Result<PhysicalAddress, ()>;

    /// Acquires a shared reference to `phys`, performing CoW break if it is copy-on-write.
    fn acquire_shared_ref(&mut self, phys: PhysicalAddress) -> SharedRef;

    /// Queues the source-page invalidation for a CoW-to-shared remap on the source flusher.
    fn queue_src_remap(
        &mut self,
        index: usize,
        old_mapped: PhysicalAddress,
        old_flags: PageFlags<A>,
    );

    /// Queues deferred release (`TlbShootdownActions::FREE`) of `old_frame` on the source flusher
    /// so its reference count drops only after the source shootdown completes.
    fn queue_src_free(&mut self, index: usize, old_frame: PhysicalAddress);

    /// Flushes the source address space's flusher: shoots down every queued source translation on
    /// active CPUs and then releases queued old frames. Must be a no-op when nothing is queued,
    /// and must leave the flusher clean so a subsequent flush (such as `Flusher::drop`) is also a
    /// no-op.
    fn flush_src(&mut self);

    /// Queues `NEW_MAPPING` for destination page `index` on the destination flusher.
    fn queue_dst_new_mapping(&mut self, index: usize, phys: PhysicalAddress);

    /// Queues deferred release (`FREE`) for `phys` on the destination flusher when mapping
    /// destination page `index` failed after taking a reference.
    fn queue_dst_free(&mut self, index: usize, phys: PhysicalAddress);

    /// Queues a destination page or emptied page table removed during mapping failure or rollback.
    fn queue_dst_unmapped(&mut self, unmapped: Unmapped);
}

/// Borrows `page_count` pages starting at `src_base` into `dst_base` in shared mode
/// (`MmapMode::Shared`).
///
/// For each source page held copy-on-write, remaps the source PTE to the new shared frame, queues
/// the source invalidation and any replaced CoW frame's deferred release on the source flusher,
/// and flushes the source flusher while the source address-space lock is still held: before any
/// source fault-in and before returning on success or on errors that retain the source lock.
///
/// # Errors
///
/// Returns `EIO` if a missing source page cannot be faulted in, or `ENOMEM` if copying a CoW
/// frame, incrementing a reference count, or allocating a destination page table fails. On error,
/// any destination pages installed earlier in the span are unmapped and queued for rollback, and
/// any prior source CoW remaps are still flushed.
pub(crate) fn borrow_shared_pages<A: Arch, SrcF: FrameAllocator, DstF: FrameAllocator>(
    src_base: VirtualAddress,
    dst_base: VirtualAddress,
    page_count: usize,
    new_flags: PageFlags<A>,
    dst_mapper: &mut PageMapper<A, DstF>,
    ops: &mut impl BorrowFmapOps<A, SrcF>,
) -> Result<(), Error> {
    let mut src_lock_held = true;
    let result: Result<(), (usize, Error)> = 'pages: {
        for mapped in 0..page_count {
            let offset = mapped.saturating_mul(A::PAGE_SIZE);
            let src_virt = src_base.add(offset);
            let dst_virt = dst_base.add(offset);

            // TODO: Error code for "scheme responded with unmapped page"?
            let (phys, page_flags) = match ops.src_mapper().translate(src_virt) {
                Some(entry) => entry,
                // TODO: ensure the correct context is hardblocked, if necessary
                None => {
                    ops.flush_src();
                    let Ok(phys) = ops.fault_in_src(mapped) else {
                        src_lock_held = false;
                        break 'pages Err((mapped, Error::new(EIO)));
                    };
                    let page_flags = ops
                        .src_mapper()
                        .translate(src_virt)
                        .expect("correct_inner mapped the page")
                        .1;
                    (phys, page_flags)
                }
            };

            let phys = match ops.acquire_shared_ref(phys) {
                SharedRef::Reused(phys) => phys,
                SharedRef::CowRemapped {
                    new_frame,
                    old_frame,
                } => {
                    // SAFETY: the caller holds the source address space's lock, so no other
                    // thread can change its tables. Remapping the page to the private copy leaves
                    // the old translation cached; `flush.ignore()` is sound because the remap and
                    // the old frame are queued on the source flusher, which `ops.flush_src()`
                    // flushes before the lock is released (and before any `fault_in_src`), so the
                    // old frame is freed only after every CPU using the source address space,
                    // this one included, has dropped the old translation.
                    let old_flags = unsafe {
                        let (old_flags, _, flush) = ops
                            .src_mapper()
                            .remap_with_full(src_virt, |_, flags| Some((new_frame, flags)))
                            .expect("page did exist");
                        flush.ignore();
                        old_flags
                    };
                    ops.queue_src_remap(mapped, phys, old_flags);
                    if let Some(old_frame) = old_frame {
                        ops.queue_src_free(mapped, old_frame);
                    }

                    // TODO: there used to be an additional remove_ref here, was that
                    // correct?

                    new_frame
                }
                SharedRef::OutOfMemory => {
                    break 'pages Err((mapped, Error::new(ENOMEM)));
                }
            };

            let dst_flags = new_flags
                // FIXME make sure this stays in sync with the MemoryType flags
                .uncacheable(page_flags.has_flag(A::ENTRY_FLAG_UNCACHEABLE))
                .device_memory(page_flags.has_flag(A::ENTRY_FLAG_DEVICE_MEMORY))
                .write_combining(page_flags.has_flag(A::ENTRY_FLAG_WRITE_COMBINING));
            // SAFETY: the caller holds the destination's lock and the span is free; the tables
            // this unlinks on failure go to `ops.queue_dst_unmapped`, which frees them only after
            // the destination shootdown. The new mapping needs no local flush:
            // `ops.queue_dst_new_mapping` covers it as NEW_MAPPING.
            let dst_mapped = unsafe {
                dst_mapper
                    .map_phys_or_unlink(dst_virt, phys, dst_flags, &mut |unmapped| {
                        ops.queue_dst_unmapped(unmapped);
                    })
                    .map(|flush| flush.ignore())
            };
            if dst_mapped.is_none() {
                // Release the reference taken for this page above.
                ops.queue_dst_free(mapped, phys);
                break 'pages Err((mapped, Error::new(ENOMEM)));
            }
            ops.queue_dst_new_mapping(mapped, phys);
        }
        Ok(())
    };
    if let Err((mapped, err)) = result {
        // No grant will own the pages mapped so far: unmap them and release the reference each
        // one took, after the destination's shootdown.
        // SAFETY: as for the mappings above.
        unsafe {
            dst_mapper.unmap_span_deferring_tables(dst_base, mapped, &mut |unmapped| {
                ops.queue_dst_unmapped(unmapped);
            });
        }
        if src_lock_held {
            ops.flush_src();
        }
        return Err(err);
    }
    ops.flush_src();
    Ok(())
}
