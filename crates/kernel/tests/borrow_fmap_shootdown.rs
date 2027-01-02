//! Host regression tests for the `Grant::borrow_fmap` CoW-to-shared remap source shootdown
//! (issue #276, PR #255, PR #277).
//!
//! Drives the kernel's actual shared-mode borrow loop (`context/borrow_fmap.rs`) against
//! emulated four-level `rmm::PageMapper` page tables, atomic per-frame reference counts, and the
//! actual `memory/tlb.rs` shootdown mailbox (`TlbInvalidation`, `TlbMailbox`, `TlbAcks`) across
//! active CPUs (`cpu_set::LogicalCpuSet`).
//!
//! A host test cannot observe a hardware CPU's stale TLB entry; an in-guest boot test is still
//! required to verify hardware invalidation across CPUs (#276).

use core::{
    cell::UnsafeCell,
    num::NonZeroUsize,
    ptr,
    sync::atomic::{fence, AtomicBool, AtomicUsize, Ordering},
};
use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
    vec::Vec,
};

use rmm::{
    Arch, FrameAllocator, FrameCount, FrameUsage, PageFlags, PageMapper, PhysicalAddress,
    TableKind, Unmapped, VirtualAddress,
};
use syscall::error::{Error, EIO, ENOMEM};

use crate::{
    borrow_fmap::{borrow_shared_pages, consume_flusher_dirty, BorrowFmapOps, SharedRef},
    cpu_set::{LogicalCpuId, LogicalCpuSet},
    tlb::{TlbAcks, TlbInvalidation, TlbMailbox},
};

const PAGE: usize = 4096;
const MEMORY_WORDS: usize = (64 * PAGE) / size_of::<u64>();
const MEMORY_BYTES: usize = MEMORY_WORDS * size_of::<u64>();

const SRC_TABLE_START: usize = PAGE;
const SRC_TABLE_FRAMES: usize = 15;
const DST_TABLE_START: usize = 16 * PAGE;
const DST_TABLE_FRAMES: usize = 16;
const DATA_FRAME_START: usize = 32 * PAGE;
const DATA_FRAME_COUNT: usize = 32;

const SRC_VIRT: usize = 0x1000_0000;
const DST_VIRT: usize = 0x2000_0000;

const CPUS: usize = 4;
const SRC_CPU: usize = 0;
const REMOTE_CPU: usize = 1;

// Mirrors `crates/kernel/src/memory/mod.rs`'s `PageInfo` bit encoding so refcount transitions
// match the kernel's `RefCount` / `add_ref` / `remove_ref` rules.
const RC_USED_NOT_FREE: usize = 1 << (usize::BITS - 1);
const RC_SHARED_NOT_COW: usize = 1 << (usize::BITS - 2);
const RC_COUNT_MASK: usize = !(RC_USED_NOT_FREE | RC_SHARED_NOT_COW);

/// Serializes the tests that share the emulated physical memory.
static TEST_LOCK: Mutex<()> = Mutex::new(());

struct TestMemory(UnsafeCell<[u64; MEMORY_WORDS]>);
// SAFETY: every test acquires `TEST_LOCK` before reading or writing `TEST_MEMORY`, and helper
// threads spawned within a test only access `TlbMailbox` and atomic refcounts, never `TEST_MEMORY`.
unsafe impl Sync for TestMemory {}
static TEST_MEMORY: TestMemory = TestMemory(UnsafeCell::new([0; MEMORY_WORDS]));
static TEST_TABLE: AtomicUsize = AtomicUsize::new(0);

#[derive(Clone, Copy)]
struct TestArch;

impl Arch for TestArch {
    const KERNEL_SEPARATE_TABLE: bool = true;
    const PAGE_SHIFT: usize = 12;
    const PAGE_ENTRY_SHIFT: usize = 9;
    const PAGE_LEVELS: usize = 4;
    const ENTRY_ADDRESS_WIDTH: usize = 40;
    const ENTRY_FLAG_DEFAULT_PAGE: usize = 1 << 0;
    const ENTRY_FLAG_DEFAULT_TABLE: usize = (1 << 0) | (1 << 1);
    const ENTRY_FLAG_PRESENT: usize = 1 << 0;
    const ENTRY_FLAG_READONLY: usize = 0;
    const ENTRY_FLAG_READWRITE: usize = 1 << 1;
    const ENTRY_FLAG_PAGE_USER: usize = 1 << 2;
    const ENTRY_FLAG_NO_EXEC: usize = 1 << 63;
    const ENTRY_FLAG_EXEC: usize = 0;
    const ENTRY_FLAG_GLOBAL: usize = 1 << 8;
    const ENTRY_FLAG_NO_GLOBAL: usize = 0;
    const ENTRY_FLAG_DEVICE_MEMORY: usize = 1 << 3;
    const ENTRY_FLAG_UNCACHEABLE: usize = 1 << 4;
    const ENTRY_FLAG_WRITE_COMBINING: usize = 1 << 5;
    const PHYS_OFFSET: usize = 0;

    unsafe fn read<T>(address: VirtualAddress) -> T {
        let offset = address.data();
        let size = size_of::<T>();
        assert!(offset
            .checked_add(size)
            .is_some_and(|end| end <= MEMORY_BYTES));
        let words = TEST_MEMORY.0.get().cast::<u64>();
        // SAFETY: range is in bounds of `TEST_MEMORY` and `TEST_LOCK` serializes access.
        unsafe { ptr::read(words.cast::<u8>().add(offset).cast::<T>()) }
    }

    unsafe fn write<T>(address: VirtualAddress, value: T) {
        let offset = address.data();
        let size = size_of::<T>();
        assert!(offset
            .checked_add(size)
            .is_some_and(|end| end <= MEMORY_BYTES));
        let words = TEST_MEMORY.0.get().cast::<u64>();
        // SAFETY: range is in bounds of `TEST_MEMORY` and `TEST_LOCK` serializes access.
        unsafe { ptr::write(words.cast::<u8>().add(offset).cast::<T>(), value) };
    }

    unsafe fn write_bytes(address: VirtualAddress, value: u8, count: usize) {
        let offset = address.data();
        assert!(offset
            .checked_add(count)
            .is_some_and(|end| end <= MEMORY_BYTES));
        let words = TEST_MEMORY.0.get().cast::<u64>();
        // SAFETY: range is in bounds of `TEST_MEMORY` and `TEST_LOCK` serializes access.
        unsafe { ptr::write_bytes(words.cast::<u8>().add(offset), value, count) };
    }

    fn invalidate(_: VirtualAddress) {}
    fn invalidate_all() {}
    fn table(_: TableKind) -> PhysicalAddress {
        PhysicalAddress::new(TEST_TABLE.load(Ordering::Relaxed))
    }
    unsafe fn set_table(_: TableKind, address: PhysicalAddress) {
        TEST_TABLE.store(address.data(), Ordering::Relaxed);
    }
    fn virt_is_valid(_: VirtualAddress) -> bool {
        true
    }
}

struct TestAlloc {
    next: usize,
    end: usize,
    freed: Vec<usize>,
}

impl TestAlloc {
    fn new(start: usize, frames: usize) -> Self {
        let end = start + frames * PAGE;
        assert!(end <= MEMORY_BYTES);
        Self {
            next: start,
            end,
            freed: Vec::new(),
        }
    }
}

// SAFETY: bump-allocated frames never overlap and lie inside `TEST_MEMORY`.
unsafe impl FrameAllocator for TestAlloc {
    fn allocate(&mut self, count: FrameCount) -> Option<PhysicalAddress> {
        let bytes = count.data().checked_mul(PAGE)?;
        let next = self.next.checked_add(bytes)?;
        if next > self.end {
            return None;
        }
        let base = self.next;
        self.next = next;
        Some(PhysicalAddress::new(base))
    }

    unsafe fn free(&mut self, address: PhysicalAddress, count: FrameCount) {
        assert_eq!(count.data(), 1);
        self.freed.push(address.data());
    }

    fn usage(&self) -> FrameUsage {
        FrameUsage::new(FrameCount::new(0), FrameCount::new(0))
    }
}

fn reset_memory() {
    // SAFETY: caller holds `TEST_LOCK`, so no other access to `TEST_MEMORY` occurs.
    unsafe {
        ptr::write_bytes(
            TEST_MEMORY.0.get().cast::<u64>().cast::<u8>(),
            0,
            MEMORY_BYTES,
        );
    }
    TEST_TABLE.store(0, Ordering::Relaxed);
}

fn write_frame_tag(phys: PhysicalAddress, tag: u64) {
    // SAFETY: caller holds `TEST_LOCK` and `phys` is a valid frame in `TEST_MEMORY`.
    unsafe { TestArch::write::<u64>(VirtualAddress::new(phys.data()), tag) };
}

fn read_frame_tag(phys: PhysicalAddress) -> u64 {
    // SAFETY: caller holds `TEST_LOCK` and `phys` is a valid frame in `TEST_MEMORY`.
    unsafe { TestArch::read::<u64>(VirtualAddress::new(phys.data())) }
}

fn copy_frame_bytes(dst: PhysicalAddress, src: PhysicalAddress) {
    let words = PAGE / size_of::<u64>();
    for w in 0..words {
        let off = w * size_of::<u64>();
        // SAFETY: caller holds `TEST_LOCK` and both frames are inside `TEST_MEMORY`.
        unsafe {
            let val = TestArch::read::<u64>(VirtualAddress::new(src.data() + off));
            TestArch::write::<u64>(VirtualAddress::new(dst.data() + off), val);
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RefCount {
    One,
    Cow(usize),
    Shared(usize),
}

impl RefCount {
    fn to_raw(self) -> usize {
        match self {
            Self::One => RC_USED_NOT_FREE | 1,
            Self::Cow(n) => {
                assert!(n >= 2);
                RC_USED_NOT_FREE | n
            }
            Self::Shared(n) => {
                assert!(n >= 2);
                RC_USED_NOT_FREE | RC_SHARED_NOT_COW | n
            }
        }
    }

    fn from_raw(raw: usize) -> Option<Self> {
        if raw & RC_USED_NOT_FREE != RC_USED_NOT_FREE {
            return None;
        }
        let n = NonZeroUsize::new(raw & RC_COUNT_MASK)?.get();
        Some(if n == 1 {
            Self::One
        } else if raw & RC_SHARED_NOT_COW == RC_SHARED_NOT_COW {
            Self::Shared(n)
        } else {
            Self::Cow(n)
        })
    }
}

struct FrameTable {
    next_frame: usize,
    end_frame: usize,
    fail_cow_alloc: bool,
    refs: BTreeMap<usize, Arc<AtomicUsize>>,
    freed: Vec<usize>,
}

impl FrameTable {
    fn new(max_frames: usize) -> Self {
        assert!(max_frames <= DATA_FRAME_COUNT);
        Self {
            next_frame: DATA_FRAME_START,
            end_frame: DATA_FRAME_START + max_frames * PAGE,
            fail_cow_alloc: false,
            refs: BTreeMap::new(),
            freed: Vec::new(),
        }
    }

    fn alloc_with_rc(&mut self, rc: RefCount) -> Option<PhysicalAddress> {
        let next = self.next_frame.checked_add(PAGE)?;
        if next > self.end_frame {
            return None;
        }
        let addr = self.next_frame;
        self.next_frame = next;
        self.refs
            .insert(addr, Arc::new(AtomicUsize::new(rc.to_raw())));
        Some(PhysicalAddress::new(addr))
    }

    fn ref_cell(&self, phys: PhysicalAddress) -> Arc<AtomicUsize> {
        Arc::clone(
            self.refs
                .get(&phys.data())
                .expect("tracked frame has a refcount entry"),
        )
    }

    fn refcount(&self, phys: PhysicalAddress) -> Option<RefCount> {
        let cell = self.refs.get(&phys.data())?;
        RefCount::from_raw(cell.load(Ordering::Acquire))
    }

    /// Mirrors `PageInfo::add_ref(RefKind::Shared)` and `cow(..., RefKind::Shared)`.
    fn acquire_shared(&mut self, phys: PhysicalAddress) -> SharedRef {
        let Some(cell) = self.refs.get(&phys.data()) else {
            // Untracked device memory: reused directly without refcounting or CoW.
            return SharedRef::Reused(phys);
        };
        match RefCount::from_raw(cell.load(Ordering::Acquire))
            .expect("cannot acquire reference to free frame")
        {
            RefCount::One => {
                cell.store(RefCount::Shared(2).to_raw(), Ordering::Release);
                SharedRef::Reused(phys)
            }
            RefCount::Shared(_) => {
                cell.fetch_add(1, Ordering::AcqRel);
                SharedRef::Reused(phys)
            }
            RefCount::Cow(_) => {
                if self.fail_cow_alloc {
                    return SharedRef::OutOfMemory;
                }
                let Some(new_frame) = self.alloc_with_rc(RefCount::Shared(2)) else {
                    return SharedRef::OutOfMemory;
                };
                copy_frame_bytes(new_frame, phys);
                SharedRef::CowRemapped {
                    new_frame,
                    old_frame: Some(phys),
                }
            }
        }
    }

    /// Mirrors `handle_free_action`: drops one reference and deallocates if the count hits zero.
    fn release(&mut self, phys: PhysicalAddress) -> (Option<RefCount>, bool) {
        let Some(cell) = self.refs.get(&phys.data()) else {
            return (None, false);
        };
        let current = RefCount::from_raw(cell.load(Ordering::Acquire))
            .expect("double release on already-zero refcount");
        match current {
            RefCount::One => {
                cell.store(0, Ordering::Release);
                self.freed.push(phys.data());
                (None, true)
            }
            RefCount::Cow(_) | RefCount::Shared(_) => {
                let prev = cell.fetch_sub(1, Ordering::AcqRel);
                let remaining = RefCount::from_raw(prev - 1);
                if remaining.is_none() {
                    cell.store(0, Ordering::Release);
                    self.freed.push(phys.data());
                    (None, true)
                } else {
                    (remaining, false)
                }
            }
        }
    }
}

struct CpuState {
    mailbox: TlbMailbox,
    flag: AtomicBool,
    invalidated_pages: Mutex<Vec<usize>>,
    full_flushes: AtomicUsize,
    shootdowns_handled: AtomicUsize,
}

struct ShootdownSystem {
    cpus: Vec<CpuState>,
}

impl ShootdownSystem {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            cpus: (0..CPUS)
                .map(|_| CpuState {
                    mailbox: TlbMailbox::new(),
                    flag: AtomicBool::new(false),
                    invalidated_pages: Mutex::new(Vec::new()),
                    full_flushes: AtomicUsize::new(0),
                    shootdowns_handled: AtomicUsize::new(0),
                })
                .collect(),
        })
    }

    /// Mirrors `PercpuBlock::maybe_handle_tlb_shootdown` on `cpu`.
    fn serve(&self, cpu: usize) -> bool {
        let me = &self.cpus[cpu];
        if !me.flag.swap(false, Ordering::Acquire) {
            return false;
        }
        me.mailbox.receive(
            |page| me.invalidated_pages.lock().unwrap().push(page),
            || {
                me.full_flushes.fetch_add(1, Ordering::SeqCst);
            },
        );
        me.shootdowns_handled.fetch_add(1, Ordering::SeqCst);
        true
    }

    fn remote_pages(&self, cpu: usize) -> Vec<usize> {
        self.cpus[cpu].invalidated_pages.lock().unwrap().clone()
    }

    fn handled(&self, cpu: usize) -> usize {
        self.cpus[cpu].shootdowns_handled.load(Ordering::SeqCst)
    }

    fn remote_full_flushes(&self, cpu: usize) -> usize {
        self.cpus[cpu].full_flushes.load(Ordering::SeqCst)
    }
}

/// Mirrors the `tlb_stats::flush_batch` counters incremented by `Flusher::flush`.
#[derive(Default, Debug, PartialEq, Eq)]
struct FlusherStats {
    flush_batches: u64,
    flush_batch_pages: u64,
    shootdowns: u64,
    shootdown_targets: u64,
    shootdown_pages: u64,
    local_pages: Vec<usize>,
    local_full_flushes: u64,
}

#[derive(Debug, PartialEq, Eq)]
enum Event {
    SrcRemapQueued(usize),
    SrcFreeQueued(usize, usize),
    SrcShootdownCompleted { targets: u32, queued_entries: usize },
    OldFrameRefDropped(usize, Option<RefCount>),
    OldFrameFreed(usize),
    FaultIn(usize),
}

enum FlusherEntry {
    Free(PhysicalAddress),
    Other,
}

enum WaitPolicy {
    /// Serve all remote CPUs inline while polling `TlbAcks` (for single-threaded tests).
    ServeInline,
    /// Yield while an external thread serves remote CPU mailboxes (for cross-thread tests).
    WaitForThreads,
}

/// Host counterpart of `context::memory::Flusher` wired to the real `TlbInvalidation`,
/// `TlbMailbox`, `TlbAcks`, and `LogicalCpuSet`.
struct HostFlusher {
    active_cpus: LogicalCpuSet,
    current_cpu: LogicalCpuId,
    system: Arc<ShootdownSystem>,
    wait_policy: WaitPolicy,
    entries: Vec<FlusherEntry>,
    dirty: bool,
    invalidation: TlbInvalidation,
}

impl HostFlusher {
    fn new(
        active_cpus: LogicalCpuSet,
        current_cpu: LogicalCpuId,
        system: Arc<ShootdownSystem>,
        wait_policy: WaitPolicy,
    ) -> Self {
        Self {
            active_cpus,
            current_cpu,
            system,
            wait_policy,
            entries: Vec::new(),
            dirty: false,
            invalidation: TlbInvalidation::new(),
        }
    }

    fn is_pending(&self) -> bool {
        !self.entries.is_empty() || self.dirty
    }

    fn queue_remap(
        &mut self,
        page_num: usize,
        frames: &mut FrameTable,
        stats: &mut FlusherStats,
        events: &mut Vec<Event>,
        src_lock_held: bool,
    ) {
        if self.entries.len() == 32 {
            self.flush(frames, stats, events, src_lock_held);
        }
        self.dirty = true;
        self.entries.push(FlusherEntry::Other);
        self.invalidation.add(page_num, 1);
    }

    fn queue_free(
        &mut self,
        page_num: usize,
        frame: PhysicalAddress,
        frames: &mut FrameTable,
        stats: &mut FlusherStats,
        events: &mut Vec<Event>,
        src_lock_held: bool,
    ) {
        if self.entries.len() == 32 {
            self.flush(frames, stats, events, src_lock_held);
        }
        self.dirty = true;
        self.entries.push(FlusherEntry::Free(frame));
        self.invalidation.add(page_num, 1);
    }

    fn flush(
        &mut self,
        frames: &mut FrameTable,
        stats: &mut FlusherStats,
        events: &mut Vec<Event>,
        src_lock_held: bool,
    ) {
        let entries = core::mem::take(&mut self.entries);
        let mut invalidation = core::mem::take(&mut self.invalidation);
        if !consume_flusher_dirty(entries.is_empty(), &mut self.dirty) {
            return;
        }
        assert!(
            src_lock_held,
            "non-empty source flusher must only run while the source address-space lock is held"
        );
        if invalidation.is_empty() {
            invalidation.set_all();
        }

        fence(Ordering::SeqCst);

        let mut acks = TlbAcks::new();
        let mut targets: u32 = 0;
        let mut remote_cpus = Vec::new();
        for cpu_id in self.active_cpus.iter() {
            if cpu_id == self.current_cpu {
                continue;
            }
            let cpu = cpu_id.get() as usize;
            let ack = self.system.cpus[cpu].mailbox.post(&invalidation);
            self.system.cpus[cpu].flag.store(true, Ordering::Release);
            acks.record(cpu_id, ack)
                .expect("CPU id fits within MAX_CPU_COUNT");
            remote_cpus.push(cpu);
            targets += 1;
        }

        if self.active_cpus.contains(self.current_cpu) {
            invalidation.invalidate(
                |page| stats.local_pages.push(page),
                || stats.local_full_flushes += 1,
            );
        }

        while acks.poll() != 0 {
            match self.wait_policy {
                WaitPolicy::ServeInline => {
                    for &cpu in &remote_cpus {
                        self.system.serve(cpu);
                    }
                }
                WaitPolicy::WaitForThreads => {
                    std::thread::yield_now();
                }
            }
        }

        let queued_entries = entries.len();
        stats.flush_batches += 1;
        stats.flush_batch_pages += queued_entries as u64;
        if targets > 0 {
            stats.shootdowns += 1;
            stats.shootdown_targets += u64::from(targets);
            stats.shootdown_pages += queued_entries as u64;
        }
        events.push(Event::SrcShootdownCompleted {
            targets,
            queued_entries,
        });

        for entry in entries {
            if let FlusherEntry::Free(frame) = entry {
                let (remaining, freed) = frames.release(frame);
                events.push(Event::OldFrameRefDropped(frame.data(), remaining));
                if freed {
                    events.push(Event::OldFrameFreed(frame.data()));
                }
            }
        }
    }
}

enum FaultInPlan {
    /// Fail with `EIO` and consume the source address-space lock (as `correct_inner` does).
    Fail,
    /// Map this frame with these flags into `src_mapper` and keep the source lock.
    Map {
        frame: PhysicalAddress,
        flags: PageFlags<TestArch>,
    },
}

struct HostBorrowOps<'a> {
    src_mapper: &'a mut PageMapper<TestArch, TestAlloc>,
    src_base: VirtualAddress,
    src_lock_held: bool,
    src_flusher: HostFlusher,
    frames: &'a mut FrameTable,
    stats: &'a mut FlusherStats,
    force_in_place_upgrade: bool,
    fault_in_plans: BTreeMap<usize, FaultInPlan>,
    dst_new_mappings: Vec<(usize, usize)>,
    dst_freed: Vec<(usize, usize)>,
    dst_unmapped: Vec<Unmapped>,
    events: &'a mut Vec<Event>,
}

impl Drop for HostBorrowOps<'_> {
    fn drop(&mut self) {
        if std::thread::panicking() {
            return;
        }
        // Mirrors `SharedBorrowOps` dropping `src_flusher` (`Flusher::drop` -> `Flusher::flush`)
        // before `guard` releases the source address space's lock. On a failed `fault_in_src`
        // (`EIO`), `src_lock_held` is already `false`, so `Flusher::drop` must be a no-op without
        // issuing a shootdown.
        self.src_flusher
            .flush(self.frames, self.stats, self.events, self.src_lock_held);
        self.src_lock_held = false;
    }
}

impl BorrowFmapOps<TestArch, TestAlloc> for HostBorrowOps<'_> {
    fn src_mapper(&mut self) -> &mut PageMapper<TestArch, TestAlloc> {
        assert!(self.src_lock_held, "source lock must be held");
        self.src_mapper
    }

    fn fault_in_src(&mut self, index: usize) -> Result<PhysicalAddress, ()> {
        self.events.push(Event::FaultIn(index));
        assert!(
            !self.src_flusher.is_pending(),
            "source flusher must be flushed before fault_in_src may drop the source lock"
        );
        match self.fault_in_plans.remove(&index) {
            Some(FaultInPlan::Map { frame, flags }) => {
                let virt = self.src_base.add(index * PAGE);
                // SAFETY: emulated page tables are owned exclusively by this test and no
                // hardware TLB caches them.
                unsafe {
                    let flush = self
                        .src_mapper
                        .map_phys(virt, frame, flags, 0)
                        .expect("source page table allocation fits");
                    flush.ignore();
                }
                Ok(frame)
            }
            Some(FaultInPlan::Fail) | None => {
                // `correct_inner` consumes `guard` on error, releasing the source lock.
                self.src_lock_held = false;
                Err(())
            }
        }
    }

    fn acquire_shared_ref(&mut self, phys: PhysicalAddress) -> SharedRef {
        if self.force_in_place_upgrade {
            let cell = self.frames.ref_cell(phys);
            cell.store(RefCount::Shared(2).to_raw(), Ordering::Release);
            return SharedRef::CowRemapped {
                new_frame: phys,
                old_frame: None,
            };
        }
        self.frames.acquire_shared(phys)
    }

    fn queue_src_remap(
        &mut self,
        index: usize,
        _old_mapped: PhysicalAddress,
        _old_flags: PageFlags<TestArch>,
    ) {
        let page_num = self.src_base.add(index * PAGE).data() / PAGE;
        self.events.push(Event::SrcRemapQueued(page_num));
        self.src_flusher.queue_remap(
            page_num,
            self.frames,
            self.stats,
            self.events,
            self.src_lock_held,
        );
    }

    fn queue_src_free(&mut self, index: usize, old_frame: PhysicalAddress) {
        let page_num = self.src_base.add(index * PAGE).data() / PAGE;
        self.events
            .push(Event::SrcFreeQueued(page_num, old_frame.data()));
        self.src_flusher.queue_free(
            page_num,
            old_frame,
            self.frames,
            self.stats,
            self.events,
            self.src_lock_held,
        );
    }

    fn flush_src(&mut self) {
        assert!(
            self.src_lock_held,
            "borrow_shared_pages must not call flush_src after fault_in_src released the source lock"
        );
        self.src_flusher
            .flush(self.frames, self.stats, self.events, self.src_lock_held);
    }

    fn queue_dst_new_mapping(&mut self, index: usize, phys: PhysicalAddress) {
        self.dst_new_mappings.push((index, phys.data()));
    }

    fn queue_dst_free(&mut self, index: usize, phys: PhysicalAddress) {
        self.dst_freed.push((index, phys.data()));
    }

    fn queue_dst_unmapped(&mut self, unmapped: Unmapped) {
        self.dst_unmapped.push(unmapped);
    }
}

fn user_ro() -> PageFlags<TestArch> {
    PageFlags::new().user(true).write(false)
}

fn user_rw() -> PageFlags<TestArch> {
    PageFlags::new().user(true).write(true)
}

fn active_two_cpus() -> LogicalCpuSet {
    let set = LogicalCpuSet::empty();
    set.atomic_set(LogicalCpuId::new(SRC_CPU as u32));
    set.atomic_set(LogicalCpuId::new(REMOTE_CPU as u32));
    set
}

fn create_mappers(
    dst_table_frames: usize,
) -> (
    PageMapper<TestArch, TestAlloc>,
    PageMapper<TestArch, TestAlloc>,
) {
    let src_alloc = TestAlloc::new(SRC_TABLE_START, SRC_TABLE_FRAMES);
    let dst_alloc = TestAlloc::new(DST_TABLE_START, dst_table_frames);
    // SAFETY: `reset_memory` cleared the emulated tables and only these mappers own them.
    let src_mapper =
        unsafe { PageMapper::create(TableKind::User, src_alloc) }.expect("source top-level table");
    // SAFETY: disjoint frame range from `src_mapper`.
    let dst_mapper = unsafe { PageMapper::create(TableKind::User, dst_alloc) }
        .expect("destination top-level table");
    (src_mapper, dst_mapper)
}

fn map_src_page(
    mapper: &mut PageMapper<TestArch, TestAlloc>,
    index: usize,
    phys: PhysicalAddress,
    flags: PageFlags<TestArch>,
) {
    let virt = VirtualAddress::new(SRC_VIRT + index * PAGE);
    // SAFETY: single-threaded test setup on owned emulated page tables; no hardware TLB caches them.
    unsafe {
        let flush = mapper
            .map_phys(virt, phys, flags, 0)
            .expect("source mapping fits");
        flush.ignore();
    }
}

/// Core issue #276 regression: a scheme maps a CoW page touched by two CPUs and shares it via
/// `Grant::borrow_fmap` (`MmapMode::Shared`). The source PTE is remapped to the new shared frame,
/// both active CPUs receive the targeted invalidation for the source page, and the old CoW frame's
/// reference count drops only after the shootdown completes.
#[test]
fn cow_to_shared_remap_shoots_down_source_cpus_and_drops_old_frame_refcount() {
    let _serial = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    reset_memory();

    let (mut src_mapper, mut dst_mapper) = create_mappers(DST_TABLE_FRAMES);
    let mut frames = FrameTable::new(DATA_FRAME_COUNT);
    let old_frame = frames.alloc_with_rc(RefCount::Cow(2)).unwrap();
    write_frame_tag(old_frame, 0xDEAD_BEEF_CAFE_BABE);
    map_src_page(&mut src_mapper, 0, old_frame, user_ro());

    let system = ShootdownSystem::new();
    let mut stats = FlusherStats::default();
    let mut events = Vec::new();
    {
        let mut ops = HostBorrowOps {
            src_mapper: &mut src_mapper,
            src_base: VirtualAddress::new(SRC_VIRT),
            src_lock_held: true,
            src_flusher: HostFlusher::new(
                active_two_cpus(),
                LogicalCpuId::new(SRC_CPU as u32),
                Arc::clone(&system),
                WaitPolicy::ServeInline,
            ),
            frames: &mut frames,
            stats: &mut stats,
            force_in_place_upgrade: false,
            fault_in_plans: BTreeMap::new(),
            dst_new_mappings: Vec::new(),
            dst_freed: Vec::new(),
            dst_unmapped: Vec::new(),
            events: &mut events,
        };

        borrow_shared_pages(
            VirtualAddress::new(SRC_VIRT),
            VirtualAddress::new(DST_VIRT),
            1,
            user_rw(),
            &mut dst_mapper,
            &mut ops,
        )
        .expect("shared borrow succeeds");
        assert!(!ops.src_flusher.is_pending());
        // Dropping `ops` mirrors `Grant::borrow_fmap`'s `drop(ops)` (`Flusher::drop` -> `flush()`),
        // which must be a no-op and must not trigger a second full (`set_all`) shootdown.
        drop(ops);
    }

    let (src_phys, src_flags) = src_mapper
        .translate(VirtualAddress::new(SRC_VIRT))
        .expect("source page stays mapped");
    let (dst_phys, dst_flags) = dst_mapper
        .translate(VirtualAddress::new(DST_VIRT))
        .expect("destination page mapped");
    assert_ne!(src_phys, old_frame, "source must point to the new copy");
    assert_eq!(dst_phys, src_phys, "source and client must share the copy");
    assert!(
        !src_flags.has_write(),
        "source remap preserves source flags"
    );
    assert!(dst_flags.has_write(), "destination uses requested flags");
    assert_eq!(
        read_frame_tag(src_phys),
        0xDEAD_BEEF_CAFE_BABE,
        "CoW copy preserves page contents"
    );

    // (a) Source shootdown was requested, accounted, and delivered ONCE to both local and remote
    // CPUs, with no second full (`set_all`) shootdown from `Flusher::drop`.
    // Both the remap entry and the deferred FREE entry queue `src_page_num`, and
    // `TlbInvalidation::add` coalesces contiguous runs rather than deduplicating identical pages.
    let src_page_num = SRC_VIRT / PAGE;
    assert_eq!(stats.flush_batches, 1);
    assert_eq!(stats.shootdowns, 1);
    assert_eq!(stats.shootdown_targets, 1);
    assert_eq!(stats.shootdown_pages, 2);
    assert_eq!(stats.local_full_flushes, 0);
    assert_eq!(stats.local_pages, [src_page_num, src_page_num]);
    assert_eq!(
        system.remote_pages(REMOTE_CPU),
        [src_page_num, src_page_num]
    );
    assert_eq!(system.handled(REMOTE_CPU), 1);
    assert_eq!(system.remote_full_flushes(REMOTE_CPU), 0);

    // (b) Old frame's refcount dropped from Cow(2) to One, and new frame is Shared(2).
    assert_eq!(frames.refcount(old_frame), Some(RefCount::One));
    assert!(
        frames.freed.is_empty(),
        "other CoW holder still owns one reference"
    );
    assert_eq!(frames.refcount(src_phys), Some(RefCount::Shared(2)));

    // Strict ordering: shootdown completed before old frame's refcount was dropped.
    assert_eq!(
        events,
        [
            Event::SrcRemapQueued(src_page_num),
            Event::SrcFreeQueued(src_page_num, old_frame.data()),
            Event::SrcShootdownCompleted {
                targets: 1,
                queued_entries: 2,
            },
            Event::OldFrameRefDropped(old_frame.data(), Some(RefCount::One)),
        ]
    );
}

/// Cross-thread shootdown ordering check: CPU 1 is active in the source address space and holds
/// off answering its `TlbMailbox` until it verifies that the old CoW frame's atomic refcount has
/// NOT yet dropped or been freed. Only after CPU 1 receives the invalidation for the remapped
/// source page and acknowledges does CPU 0 release (and deallocate, when last ref) the old frame.
#[test]
fn old_frame_is_released_only_after_remote_cpu_acknowledges_shootdown() {
    let _serial = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    reset_memory();

    let (mut src_mapper, mut dst_mapper) = create_mappers(DST_TABLE_FRAMES);
    let mut frames = FrameTable::new(DATA_FRAME_COUNT);
    let old_frame = frames.alloc_with_rc(RefCount::Cow(2)).unwrap();
    let old_rc = frames.ref_cell(old_frame);
    map_src_page(&mut src_mapper, 0, old_frame, user_ro());

    let system = ShootdownSystem::new();
    let remote_system = Arc::clone(&system);
    let remote_rc = Arc::clone(&old_rc);
    let remote_saw_unreleased = Arc::new(AtomicBool::new(false));
    let remote_saw_flag = Arc::clone(&remote_saw_unreleased);
    let borrow_finished = Arc::new(AtomicBool::new(false));
    let remote_done = Arc::clone(&borrow_finished);

    let remote_thread = std::thread::spawn(move || {
        // Wait until CPU 0 posts the source shootdown to CPU 1's mailbox, or exit cleanly if
        // `borrow_shared_pages` returned without flushing so a regression fails instead of hanging.
        while !remote_system.cpus[REMOTE_CPU].flag.load(Ordering::Acquire) {
            if remote_done.load(Ordering::Acquire) {
                return;
            }
            std::thread::yield_now();
        }
        // Before acknowledging the shootdown, the old CoW frame must still be referenced.
        let before_ack = RefCount::from_raw(remote_rc.load(Ordering::Acquire));
        assert_eq!(
            before_ack,
            Some(RefCount::Cow(2)),
            "old frame refcount dropped before remote CPU acknowledged the shootdown"
        );
        // Simulate the other CoW holder releasing its own reference while the shootdown is in
        // flight, so the source flusher's post-shootdown FREE drops the final reference.
        remote_rc.store(RefCount::One.to_raw(), Ordering::Release);
        remote_saw_flag.store(true, Ordering::Release);
        assert!(remote_system.serve(REMOTE_CPU));
        // Keep serving until `drop(ops)` finishes so a buggy drop-time flush fails assertions
        // cleanly instead of deadlocking.
        while !remote_done.load(Ordering::Acquire) {
            if !remote_system.serve(REMOTE_CPU) {
                std::thread::yield_now();
            }
        }
    });

    let mut stats = FlusherStats::default();
    let mut events = Vec::new();
    let res = {
        let mut ops = HostBorrowOps {
            src_mapper: &mut src_mapper,
            src_base: VirtualAddress::new(SRC_VIRT),
            src_lock_held: true,
            src_flusher: HostFlusher::new(
                active_two_cpus(),
                LogicalCpuId::new(SRC_CPU as u32),
                Arc::clone(&system),
                WaitPolicy::WaitForThreads,
            ),
            frames: &mut frames,
            stats: &mut stats,
            force_in_place_upgrade: false,
            fault_in_plans: BTreeMap::new(),
            dst_new_mappings: Vec::new(),
            dst_freed: Vec::new(),
            dst_unmapped: Vec::new(),
            events: &mut events,
        };

        let res = borrow_shared_pages(
            VirtualAddress::new(SRC_VIRT),
            VirtualAddress::new(DST_VIRT),
            1,
            user_rw(),
            &mut dst_mapper,
            &mut ops,
        );
        drop(ops);
        res
    };
    borrow_finished.store(true, Ordering::Release);
    remote_thread.join().unwrap();
    res.expect("shared borrow succeeds");

    assert!(remote_saw_unreleased.load(Ordering::Acquire));
    assert_eq!(
        system.remote_pages(REMOTE_CPU),
        [SRC_VIRT / PAGE, SRC_VIRT / PAGE]
    );
    assert_eq!(system.handled(REMOTE_CPU), 1);
    assert_eq!(system.remote_full_flushes(REMOTE_CPU), 0);
    assert_eq!(stats.flush_batches, 1);
    assert_eq!(stats.shootdowns, 1);
    assert_eq!(stats.local_full_flushes, 0);
    // Final reference dropped after the shootdown, so the old frame was deallocated.
    assert_eq!(frames.refcount(old_frame), None);
    assert_eq!(frames.freed, [old_frame.data()]);
    assert_eq!(events.last(), Some(&Event::OldFrameFreed(old_frame.data())));
}

/// Already-shared, exclusively-owned (`RefCount::One`), and untracked device pages do not trigger
/// a source remap or shootdown, and device memory-type flags propagate to the destination PTE.
#[test]
fn non_cow_and_device_pages_need_no_source_shootdown_and_preserve_memory_types() {
    let _serial = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    reset_memory();

    let (mut src_mapper, mut dst_mapper) = create_mappers(DST_TABLE_FRAMES);
    let mut frames = FrameTable::new(DATA_FRAME_COUNT);
    let one_frame = frames.alloc_with_rc(RefCount::One).unwrap();
    let shared_frame = frames.alloc_with_rc(RefCount::Shared(2)).unwrap();
    // Untracked device frame outside `FrameTable`.
    let device_frame = PhysicalAddress::new(0x0040_0000);

    map_src_page(&mut src_mapper, 0, one_frame, user_rw());
    map_src_page(&mut src_mapper, 1, shared_frame, user_rw());
    map_src_page(
        &mut src_mapper,
        2,
        device_frame,
        user_rw()
            .uncacheable(true)
            .device_memory(true)
            .write_combining(true),
    );

    let system = ShootdownSystem::new();
    let mut stats = FlusherStats::default();
    let mut events = Vec::new();
    {
        let mut ops = HostBorrowOps {
            src_mapper: &mut src_mapper,
            src_base: VirtualAddress::new(SRC_VIRT),
            src_lock_held: true,
            src_flusher: HostFlusher::new(
                active_two_cpus(),
                LogicalCpuId::new(SRC_CPU as u32),
                Arc::clone(&system),
                WaitPolicy::ServeInline,
            ),
            frames: &mut frames,
            stats: &mut stats,
            force_in_place_upgrade: false,
            fault_in_plans: BTreeMap::new(),
            dst_new_mappings: Vec::new(),
            dst_freed: Vec::new(),
            dst_unmapped: Vec::new(),
            events: &mut events,
        };

        borrow_shared_pages(
            VirtualAddress::new(SRC_VIRT),
            VirtualAddress::new(DST_VIRT),
            3,
            user_rw(),
            &mut dst_mapper,
            &mut ops,
        )
        .expect("borrowing non-CoW and device pages succeeds");
        drop(ops);
    }

    assert_eq!(stats.flush_batches, 0);
    assert_eq!(stats.shootdowns, 0);
    assert_eq!(stats.local_full_flushes, 0);
    assert_eq!(system.handled(REMOTE_CPU), 0);
    assert_eq!(system.remote_full_flushes(REMOTE_CPU), 0);
    assert!(events.is_empty());

    assert_eq!(frames.refcount(one_frame), Some(RefCount::Shared(2)));
    assert_eq!(frames.refcount(shared_frame), Some(RefCount::Shared(3)));

    let (dev_phys, dev_flags) = dst_mapper
        .translate(VirtualAddress::new(DST_VIRT + 2 * PAGE))
        .expect("device page mapped in destination");
    assert_eq!(dev_phys, device_frame);
    assert!(dev_flags.has_flag(TestArch::ENTRY_FLAG_UNCACHEABLE));
    assert!(dev_flags.has_flag(TestArch::ENTRY_FLAG_DEVICE_MEMORY));
    assert!(dev_flags.has_flag(TestArch::ENTRY_FLAG_WRITE_COMBINING));
}

/// If `cow()` upgrades an exclusively owned frame in place (`old_frame: None`), the source remap
/// invalidation is still queued and flushed, while no `FREE` is queued for the frame.
#[test]
fn in_place_cow_upgrade_still_shoots_down_source_without_freeing_frame() {
    let _serial = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    reset_memory();

    let (mut src_mapper, mut dst_mapper) = create_mappers(DST_TABLE_FRAMES);
    let mut frames = FrameTable::new(DATA_FRAME_COUNT);
    let frame = frames.alloc_with_rc(RefCount::One).unwrap();
    map_src_page(&mut src_mapper, 0, frame, user_ro());

    let system = ShootdownSystem::new();
    let mut stats = FlusherStats::default();
    let mut events = Vec::new();
    {
        let mut ops = HostBorrowOps {
            src_mapper: &mut src_mapper,
            src_base: VirtualAddress::new(SRC_VIRT),
            src_lock_held: true,
            src_flusher: HostFlusher::new(
                active_two_cpus(),
                LogicalCpuId::new(SRC_CPU as u32),
                Arc::clone(&system),
                WaitPolicy::ServeInline,
            ),
            frames: &mut frames,
            stats: &mut stats,
            force_in_place_upgrade: true,
            fault_in_plans: BTreeMap::new(),
            dst_new_mappings: Vec::new(),
            dst_freed: Vec::new(),
            dst_unmapped: Vec::new(),
            events: &mut events,
        };

        borrow_shared_pages(
            VirtualAddress::new(SRC_VIRT),
            VirtualAddress::new(DST_VIRT),
            1,
            user_rw(),
            &mut dst_mapper,
            &mut ops,
        )
        .expect("in-place upgrade succeeds");
        drop(ops);
    }

    let src_page_num = SRC_VIRT / PAGE;
    assert_eq!(stats.flush_batches, 1);
    assert_eq!(stats.shootdowns, 1);
    assert_eq!(stats.shootdown_pages, 1);
    assert_eq!(stats.local_full_flushes, 0);
    assert_eq!(system.handled(REMOTE_CPU), 1);
    assert_eq!(system.remote_full_flushes(REMOTE_CPU), 0);
    assert_eq!(system.remote_pages(REMOTE_CPU), [src_page_num]);
    assert_eq!(frames.refcount(frame), Some(RefCount::Shared(2)));
    assert!(frames.freed.is_empty());
    assert_eq!(
        events,
        [
            Event::SrcRemapQueued(src_page_num),
            Event::SrcShootdownCompleted {
                targets: 1,
                queued_entries: 1,
            },
        ]
    );
}

/// PR #277 + issue #276: if a later page fails with `ENOMEM` (either in CoW copy or when
/// allocating a destination page table), earlier destination mappings are rolled back and the
/// source flusher is STILL flushed while the source lock is held so earlier CoW remaps are shot
/// down and their old frames released.
#[test]
fn mid_span_oom_rolls_back_destination_and_still_flushes_prior_source_cow_remaps() {
    let _serial = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    reset_memory();

    // Case 1: page 0 CoW succeeds, page 1 CoW allocation runs out of memory.
    {
        let (mut src_mapper, mut dst_mapper) = create_mappers(DST_TABLE_FRAMES);
        // Only 3 data frames: 2 initial CoW pages + 1 spare for page 0's copy; page 1 OOMs.
        let mut frames = FrameTable::new(3);
        let old0 = frames.alloc_with_rc(RefCount::Cow(2)).unwrap();
        let old1 = frames.alloc_with_rc(RefCount::Cow(2)).unwrap();
        map_src_page(&mut src_mapper, 0, old0, user_ro());
        map_src_page(&mut src_mapper, 1, old1, user_ro());

        let system = ShootdownSystem::new();
        let mut stats = FlusherStats::default();
        let mut events = Vec::new();
        let dst_unmapped = {
            let mut ops = HostBorrowOps {
                src_mapper: &mut src_mapper,
                src_base: VirtualAddress::new(SRC_VIRT),
                src_lock_held: true,
                src_flusher: HostFlusher::new(
                    active_two_cpus(),
                    LogicalCpuId::new(SRC_CPU as u32),
                    Arc::clone(&system),
                    WaitPolicy::ServeInline,
                ),
                frames: &mut frames,
                stats: &mut stats,
                force_in_place_upgrade: false,
                fault_in_plans: BTreeMap::new(),
                dst_new_mappings: Vec::new(),
                dst_freed: Vec::new(),
                dst_unmapped: Vec::new(),
                events: &mut events,
            };

            let err = borrow_shared_pages(
                VirtualAddress::new(SRC_VIRT),
                VirtualAddress::new(DST_VIRT),
                2,
                user_rw(),
                &mut dst_mapper,
                &mut ops,
            )
            .unwrap_err();
            assert_eq!(err, Error::new(ENOMEM));
            let dst_unmapped = core::mem::take(&mut ops.dst_unmapped);
            drop(ops);
            dst_unmapped
        };

        // Destination page 0 was rolled back and queued for unmap/free.
        assert!(dst_mapper
            .translate(VirtualAddress::new(DST_VIRT))
            .is_none());
        let (new0, _) = src_mapper
            .translate(VirtualAddress::new(SRC_VIRT))
            .expect("source page 0 stays remapped to its copy");
        assert_ne!(new0, old0);
        assert!(dst_unmapped.contains(&Unmapped::Page(new0)));

        // Source shootdown still ran ONCE for page 0, and old0's refcount dropped!
        assert_eq!(stats.flush_batches, 1);
        assert_eq!(stats.shootdowns, 1);
        assert_eq!(stats.local_full_flushes, 0);
        assert_eq!(system.handled(REMOTE_CPU), 1);
        assert_eq!(system.remote_full_flushes(REMOTE_CPU), 0);
        assert_eq!(
            system.remote_pages(REMOTE_CPU),
            [SRC_VIRT / PAGE, SRC_VIRT / PAGE]
        );
        assert_eq!(frames.refcount(old0), Some(RefCount::One));
        assert_eq!(frames.refcount(old1), Some(RefCount::Cow(2)));
    }

    // Case 2: destination page-table exhaustion on page 1 (crossing a 2 MiB boundary).
    {
        reset_memory();
        // Top-level table + PDPT + PD + PT for page 0 (4 frames); page 1 needs a second PT.
        let (mut src_mapper, mut dst_mapper) = create_mappers(4);
        let mut frames = FrameTable::new(DATA_FRAME_COUNT);
        let old0 = frames.alloc_with_rc(RefCount::Cow(2)).unwrap();
        let old1 = frames.alloc_with_rc(RefCount::Cow(2)).unwrap();
        map_src_page(&mut src_mapper, 0, old0, user_ro());
        map_src_page(&mut src_mapper, 1, old1, user_ro());

        let system = ShootdownSystem::new();
        let mut stats = FlusherStats::default();
        let mut events = Vec::new();
        let dst_boundary = VirtualAddress::new(0x1FF000);
        let dst_freed = {
            let mut ops = HostBorrowOps {
                src_mapper: &mut src_mapper,
                src_base: VirtualAddress::new(SRC_VIRT),
                src_lock_held: true,
                src_flusher: HostFlusher::new(
                    active_two_cpus(),
                    LogicalCpuId::new(SRC_CPU as u32),
                    Arc::clone(&system),
                    WaitPolicy::ServeInline,
                ),
                frames: &mut frames,
                stats: &mut stats,
                force_in_place_upgrade: false,
                fault_in_plans: BTreeMap::new(),
                dst_new_mappings: Vec::new(),
                dst_freed: Vec::new(),
                dst_unmapped: Vec::new(),
                events: &mut events,
            };

            let err = borrow_shared_pages(
                VirtualAddress::new(SRC_VIRT),
                dst_boundary,
                2,
                user_rw(),
                &mut dst_mapper,
                &mut ops,
            )
            .unwrap_err();
            assert_eq!(err, Error::new(ENOMEM));
            let dst_freed = core::mem::take(&mut ops.dst_freed);
            drop(ops);
            dst_freed
        };

        // Destination rolled back page 0 AND queued FREE for page 1's newly acquired frame.
        assert!(dst_mapper.translate(dst_boundary).is_none());
        assert!(dst_mapper.translate(dst_boundary.add(PAGE)).is_none());
        let (new1, _) = src_mapper
            .translate(VirtualAddress::new(SRC_VIRT + PAGE))
            .expect("source page 1 was remapped before destination OOM");
        assert_eq!(dst_freed, [(1, new1.data())]);

        // Both source remaps (page 0 and page 1) were shot down in ONE pass and both old frames
        // dropped refs.
        assert_eq!(stats.flush_batches, 1);
        assert_eq!(stats.shootdowns, 1);
        assert_eq!(stats.local_full_flushes, 0);
        assert_eq!(system.handled(REMOTE_CPU), 1);
        assert_eq!(system.remote_full_flushes(REMOTE_CPU), 0);
        assert_eq!(
            system.remote_pages(REMOTE_CPU),
            [
                SRC_VIRT / PAGE,
                SRC_VIRT / PAGE,
                SRC_VIRT / PAGE + 1,
                SRC_VIRT / PAGE + 1
            ]
        );
        assert_eq!(frames.refcount(old0), Some(RefCount::One));
        assert_eq!(frames.refcount(old1), Some(RefCount::One));
    }
}

/// Before faulting in a missing source page (`correct_inner`, which may drop the source lock and
/// consumes the guard on failure), any queued source CoW remaps are flushed first. Tests both a
/// successful fault-in and a failing fault-in (`EIO`) that releases the source lock.
#[test]
fn missing_source_page_flushes_prior_cow_remaps_before_fault_in() {
    let _serial = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    reset_memory();

    // Case 1: fault-in succeeds with a second CoW page.
    {
        let (mut src_mapper, mut dst_mapper) = create_mappers(DST_TABLE_FRAMES);
        let mut frames = FrameTable::new(DATA_FRAME_COUNT);
        let old0 = frames.alloc_with_rc(RefCount::Cow(2)).unwrap();
        let old1 = frames.alloc_with_rc(RefCount::Cow(2)).unwrap();
        map_src_page(&mut src_mapper, 0, old0, user_ro());

        let mut fault_in_plans = BTreeMap::new();
        fault_in_plans.insert(
            1,
            FaultInPlan::Map {
                frame: old1,
                flags: user_ro(),
            },
        );

        let system = ShootdownSystem::new();
        let mut stats = FlusherStats::default();
        let mut events = Vec::new();
        {
            let mut ops = HostBorrowOps {
                src_mapper: &mut src_mapper,
                src_base: VirtualAddress::new(SRC_VIRT),
                src_lock_held: true,
                src_flusher: HostFlusher::new(
                    active_two_cpus(),
                    LogicalCpuId::new(SRC_CPU as u32),
                    Arc::clone(&system),
                    WaitPolicy::ServeInline,
                ),
                frames: &mut frames,
                stats: &mut stats,
                force_in_place_upgrade: false,
                fault_in_plans,
                dst_new_mappings: Vec::new(),
                dst_freed: Vec::new(),
                dst_unmapped: Vec::new(),
                events: &mut events,
            };

            borrow_shared_pages(
                VirtualAddress::new(SRC_VIRT),
                VirtualAddress::new(DST_VIRT),
                2,
                user_rw(),
                &mut dst_mapper,
                &mut ops,
            )
            .expect("borrow succeeds after fault-in");
            drop(ops);
        }

        // Two separate targeted shootdowns: one before fault_in(1) for page 0, and one at the end
        // for page 1; no third full (`set_all`) shootdown on `drop(ops)`.
        assert_eq!(stats.flush_batches, 2);
        assert_eq!(stats.shootdowns, 2);
        assert_eq!(stats.local_full_flushes, 0);
        assert_eq!(system.handled(REMOTE_CPU), 2);
        assert_eq!(system.remote_full_flushes(REMOTE_CPU), 0);
        assert_eq!(
            system.remote_pages(REMOTE_CPU),
            [
                SRC_VIRT / PAGE,
                SRC_VIRT / PAGE,
                SRC_VIRT / PAGE + 1,
                SRC_VIRT / PAGE + 1
            ]
        );
        assert_eq!(frames.refcount(old0), Some(RefCount::One));
        assert_eq!(frames.refcount(old1), Some(RefCount::One));

        let first_shootdown = events
            .iter()
            .position(|e| matches!(e, Event::SrcShootdownCompleted { .. }))
            .expect("first shootdown recorded");
        let fault_in_pos = events
            .iter()
            .position(|e| *e == Event::FaultIn(1))
            .expect("fault_in recorded");
        assert!(
            first_shootdown < fault_in_pos,
            "page 0 shootdown must complete before fault_in(1)"
        );
    }

    // Case 2: fault-in fails (`EIO`) and consumes the source lock; page 0 was already flushed
    // while the lock was held, `borrow_shared_pages` does not call `flush_src` after lock loss,
    // and `drop(ops)` (`Flusher::drop`) is a clean no-op with no unlocked `set_all` shootdown.
    {
        reset_memory();
        let (mut src_mapper, mut dst_mapper) = create_mappers(DST_TABLE_FRAMES);
        let mut frames = FrameTable::new(DATA_FRAME_COUNT);
        let old0 = frames.alloc_with_rc(RefCount::Cow(2)).unwrap();
        map_src_page(&mut src_mapper, 0, old0, user_ro());

        let mut fault_in_plans = BTreeMap::new();
        fault_in_plans.insert(1, FaultInPlan::Fail);

        let system = ShootdownSystem::new();
        let mut stats = FlusherStats::default();
        let mut events = Vec::new();
        {
            let mut ops = HostBorrowOps {
                src_mapper: &mut src_mapper,
                src_base: VirtualAddress::new(SRC_VIRT),
                src_lock_held: true,
                src_flusher: HostFlusher::new(
                    active_two_cpus(),
                    LogicalCpuId::new(SRC_CPU as u32),
                    Arc::clone(&system),
                    WaitPolicy::ServeInline,
                ),
                frames: &mut frames,
                stats: &mut stats,
                force_in_place_upgrade: false,
                fault_in_plans,
                dst_new_mappings: Vec::new(),
                dst_freed: Vec::new(),
                dst_unmapped: Vec::new(),
                events: &mut events,
            };

            let err = borrow_shared_pages(
                VirtualAddress::new(SRC_VIRT),
                VirtualAddress::new(DST_VIRT),
                2,
                user_rw(),
                &mut dst_mapper,
                &mut ops,
            )
            .unwrap_err();
            assert_eq!(err, Error::new(EIO));
            assert!(
                !ops.src_lock_held,
                "failed fault-in consumed the source lock"
            );
            drop(ops);
        }

        assert_eq!(stats.flush_batches, 1);
        assert_eq!(stats.shootdowns, 1);
        assert_eq!(stats.local_full_flushes, 0);
        assert_eq!(system.handled(REMOTE_CPU), 1);
        assert_eq!(system.remote_full_flushes(REMOTE_CPU), 0);
        assert_eq!(
            system.remote_pages(REMOTE_CPU),
            [SRC_VIRT / PAGE, SRC_VIRT / PAGE]
        );
        assert_eq!(frames.refcount(old0), Some(RefCount::One));
        assert!(dst_mapper
            .translate(VirtualAddress::new(DST_VIRT))
            .is_none());

        let shootdown_positions: Vec<usize> = events
            .iter()
            .enumerate()
            .filter_map(|(i, e)| matches!(e, Event::SrcShootdownCompleted { .. }).then_some(i))
            .collect();
        let fault_in_pos = events
            .iter()
            .position(|e| *e == Event::FaultIn(1))
            .expect("fault_in recorded");
        assert_eq!(shootdown_positions.len(), 1);
        assert!(
            shootdown_positions[0] < fault_in_pos,
            "source shootdown must complete before fault_in(1) releases the source lock"
        );
    }
}

/// Regression for PR #521 review finding: flushing a non-empty source batch before `fault_in_src`
/// (followed by a non-CoW page that queues nothing further) or before `drop(ops)` (`Flusher::drop`)
/// must leave the flusher clean so neither the trailing `flush_src()` nor `Flusher::drop` issues
/// a redundant full (`set_all`) shootdown, and flushing after a 32-entry queue overflow plus drop
/// after releasing the source lock is likewise idempotent.
#[test]
fn flusher_flush_is_idempotent_across_mid_loop_fault_in_overflow_and_drop() {
    let _serial = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    reset_memory();

    // Case 1: page 0 CoW remap -> pre-fault-in flush -> page 1 faults in as already-shared
    // (no further source remaps) -> trailing flush_src() + drop(ops) must not fire a second
    // full (`set_all`) shootdown.
    {
        let (mut src_mapper, mut dst_mapper) = create_mappers(DST_TABLE_FRAMES);
        let mut frames = FrameTable::new(DATA_FRAME_COUNT);
        let old0 = frames.alloc_with_rc(RefCount::Cow(2)).unwrap();
        let shared1 = frames.alloc_with_rc(RefCount::Shared(2)).unwrap();
        map_src_page(&mut src_mapper, 0, old0, user_ro());

        let mut fault_in_plans = BTreeMap::new();
        fault_in_plans.insert(
            1,
            FaultInPlan::Map {
                frame: shared1,
                flags: user_rw(),
            },
        );

        let system = ShootdownSystem::new();
        let mut stats = FlusherStats::default();
        let mut events = Vec::new();
        {
            let mut ops = HostBorrowOps {
                src_mapper: &mut src_mapper,
                src_base: VirtualAddress::new(SRC_VIRT),
                src_lock_held: true,
                src_flusher: HostFlusher::new(
                    active_two_cpus(),
                    LogicalCpuId::new(SRC_CPU as u32),
                    Arc::clone(&system),
                    WaitPolicy::ServeInline,
                ),
                frames: &mut frames,
                stats: &mut stats,
                force_in_place_upgrade: false,
                fault_in_plans,
                dst_new_mappings: Vec::new(),
                dst_freed: Vec::new(),
                dst_unmapped: Vec::new(),
                events: &mut events,
            };

            borrow_shared_pages(
                VirtualAddress::new(SRC_VIRT),
                VirtualAddress::new(DST_VIRT),
                2,
                user_rw(),
                &mut dst_mapper,
                &mut ops,
            )
            .expect("borrow succeeds");
            drop(ops);
        }

        assert_eq!(stats.flush_batches, 1);
        assert_eq!(stats.shootdowns, 1);
        assert_eq!(stats.local_full_flushes, 0);
        assert_eq!(system.handled(REMOTE_CPU), 1);
        assert_eq!(system.remote_full_flushes(REMOTE_CPU), 0);
        assert_eq!(
            system.remote_pages(REMOTE_CPU),
            [SRC_VIRT / PAGE, SRC_VIRT / PAGE]
        );
        assert_eq!(frames.refcount(old0), Some(RefCount::One));
        assert_eq!(frames.refcount(shared1), Some(RefCount::Shared(3)));
    }

    // Case 2: direct `HostFlusher` overflow (>32 queued entries) followed by explicit flush and
    // simulated `Flusher::drop` after the source lock is released must run exactly two targeted
    // batches and zero `set_all` flushes.
    {
        let mut frames = FrameTable::new(DATA_FRAME_COUNT);
        let system = ShootdownSystem::new();
        let mut stats = FlusherStats::default();
        let mut events = Vec::new();
        let mut flusher = HostFlusher::new(
            active_two_cpus(),
            LogicalCpuId::new(SRC_CPU as u32),
            Arc::clone(&system),
            WaitPolicy::ServeInline,
        );

        let base_page = SRC_VIRT / PAGE;
        for i in 0..33 {
            flusher.queue_remap(base_page + i, &mut frames, &mut stats, &mut events, true);
        }
        // Entry 33 triggered the 32-entry capacity flush and left entry 33 queued and dirty.
        assert_eq!(stats.flush_batches, 1);
        assert!(flusher.is_pending());

        // Explicit flush drains entry 33 and clears `dirty`.
        flusher.flush(&mut frames, &mut stats, &mut events, true);
        assert_eq!(stats.flush_batches, 2);
        assert!(!flusher.is_pending());

        // Simulated `Flusher::drop` after the source lock is gone must be a complete no-op.
        flusher.flush(&mut frames, &mut stats, &mut events, false);
        assert_eq!(stats.flush_batches, 2);
        assert_eq!(stats.shootdowns, 2);
        assert_eq!(stats.local_full_flushes, 0);
        assert_eq!(system.handled(REMOTE_CPU), 2);
        assert_eq!(system.remote_full_flushes(REMOTE_CPU), 0);
    }
}
