//! Host test for the host-visible trace ring mapping arithmetic (#378).
//!
//! The kernel borrows a host ring's physical pages from the reserved host-ring region when
//! a guest reader maps `kernel.trace/cpu/<n>`. This checks that the region slice for a
//! `RegionLayout`-shaped region yields the whole ring's page run, aligned and in bounds.

#[path = "../src/reserved/pages.rs"]
mod reserved_pages;

#[path = "../src/memory/physmap_run.rs"]
mod physmap_run;

const PAGE: usize = 4096;
const DIRECTORY_BYTES: usize = PAGE;
const RING_HEADER_BYTES: usize = PAGE;

fn host_ring_bytes(kib: u32) -> usize {
    RING_HEADER_BYTES + (kib as usize) * 1024
}

#[test]
fn host_rings_map_the_whole_reserved_page_run() {
    let base = 0x2000_0000usize;
    let cpus = 4usize;
    let ring = host_ring_bytes(4096);
    let region = DIRECTORY_BYTES + cpus * ring;
    for cpu in 0..cpus {
        let offset = DIRECTORY_BYTES + cpu * ring;
        let (phys, pages) =
            reserved_pages::range(base, region, offset, ring, PAGE).expect("ring is in the region");
        assert_eq!(
            phys,
            base + offset,
            "CPU {cpu} ring starts at its layout offset"
        );
        assert_eq!(pages, ring / PAGE, "CPU {cpu} ring maps every page");
        assert_eq!(pages * PAGE, ring);
    }
    assert_eq!(
        reserved_pages::range(base, region, DIRECTORY_BYTES, region, PAGE),
        None,
        "a mapping cannot run past the reserved region"
    );
}

#[test]
fn ordinary_ring_mapping_size_is_unchanged() {
    // `CPU_MAP_BYTES` is the shared header page plus `CPU_RING_WORDS` data words.
    let bytes = RING_HEADER_BYTES + 8192 * 8;
    assert_eq!(bytes, 17 * PAGE);
    let (phys, pages) =
        reserved_pages::range(0x1000_0000, 17 * PAGE, 0, bytes, PAGE).expect("whole region");
    assert_eq!(phys, 0x1000_0000);
    assert_eq!(pages, 17);
}

mod eager_physical_mapping {
    use core::{
        cell::UnsafeCell,
        ptr,
        sync::atomic::{AtomicUsize, Ordering},
    };
    use std::{sync::Mutex, vec::Vec};

    use rmm::{
        Arch, FrameAllocator, FrameCount, FrameUsage, MapSpanError, PageFlags, PageMapper,
        PhysicalAddress, TableKind, Unmapped, VirtualAddress,
    };

    use super::{
        physmap_run::{self, Run, RunFlush},
        PAGE,
    };

    const MEMORY_WORDS: usize = (64 * PAGE) / size_of::<u64>();
    const MEMORY_BYTES: usize = MEMORY_WORDS * size_of::<u64>();
    const FIRST_FRAME: usize = PAGE;
    const DATA_PHYS: usize = 0x8000;

    /// Serializes the tests that share the emulated memory.
    static TEST_LOCK: Mutex<()> = Mutex::new(());

    struct TestMemory(UnsafeCell<[u64; MEMORY_WORDS]>);
    // SAFETY: every access is made while `TEST_LOCK` is held by the current test, and the
    // host tests run one mapping at a time.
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
            // SAFETY: the range is inside the static memory, and the test lock keeps every
            // test from writing it at the same time.
            unsafe { ptr::read(words.cast::<u8>().add(offset).cast::<T>()) }
        }

        unsafe fn write<T>(address: VirtualAddress, value: T) {
            let offset = address.data();
            let size = size_of::<T>();
            assert!(offset
                .checked_add(size)
                .is_some_and(|end| end <= MEMORY_BYTES));
            let words = TEST_MEMORY.0.get().cast::<u64>();
            // SAFETY: the range is inside the static memory, and the test lock keeps every
            // test from reading or writing it at the same time.
            unsafe { ptr::write(words.cast::<u8>().add(offset).cast::<T>(), value) };
        }

        unsafe fn write_bytes(address: VirtualAddress, value: u8, count: usize) {
            let offset = address.data();
            assert!(offset
                .checked_add(count)
                .is_some_and(|end| end <= MEMORY_BYTES));
            let words = TEST_MEMORY.0.get().cast::<u64>();
            // SAFETY: the range is inside the static memory, and the test lock keeps every
            // test from reading or writing it at the same time.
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

    // SAFETY: frames come from a bump pointer below `end`, never handed out twice, and inside
    // the emulated memory.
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

    struct RecordingFlush {
        new_mappings: Vec<usize>,
        unmapped: Vec<Unmapped>,
    }

    impl RunFlush for RecordingFlush {
        fn new_mapping(&mut self, index: usize) {
            self.new_mappings.push(index);
        }

        fn unmapped(&mut self, unmapped: Unmapped) {
            self.unmapped.push(unmapped);
        }
    }

    fn reset_memory() {
        // SAFETY: the test holds `TEST_LOCK`, so no other test accesses the memory.
        unsafe {
            ptr::write_bytes(
                TEST_MEMORY.0.get().cast::<u64>().cast::<u8>(),
                0,
                MEMORY_BYTES,
            );
        }
        TEST_TABLE.store(0, Ordering::Relaxed);
    }

    fn flags() -> PageFlags<TestArch> {
        PageFlags::new().user(true).write(true)
    }

    fn run(virt: usize, phys: usize, pages: usize, all_or_nothing: bool) -> Run {
        Run {
            virt: VirtualAddress::new(virt),
            phys: PhysicalAddress::new(phys),
            pages,
            limit: pages,
            all_or_nothing,
        }
    }

    fn tables(unmapped: &[Unmapped]) -> Vec<usize> {
        let mut tables: Vec<usize> = unmapped
            .iter()
            .filter_map(|u| match u {
                Unmapped::Table(address) => Some(address.data()),
                Unmapped::Page(_) => None,
            })
            .collect();
        tables.sort();
        tables
    }

    fn pages(unmapped: &[Unmapped]) -> Vec<usize> {
        unmapped
            .iter()
            .filter_map(|u| match u {
                Unmapped::Page(address) => Some(address.data()),
                Unmapped::Table(_) => None,
            })
            .collect()
    }

    #[test]
    fn eager_mapping_fails_when_the_first_leaf_table_is_missing() {
        let _serial = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        reset_memory();
        let mut alloc = TestAlloc::new(FIRST_FRAME, 3);
        // SAFETY: the emulated tables are empty and only this mapper uses them.
        let mut mapper =
            unsafe { PageMapper::create(TableKind::User, &mut alloc) }.expect("top-level table");
        let mut flush = RecordingFlush {
            new_mappings: Vec::new(),
            unmapped: Vec::new(),
        };
        let virt = VirtualAddress::new(0x1000_0000);
        let result = physmap_run::map_run(
            &mut mapper,
            run(0x1000_0000, DATA_PHYS, 2, true),
            flags(),
            &mut flush,
        );

        assert_eq!(result, Err(MapSpanError { page: 0 }));
        assert!(mapper.translate(virt).is_none());
        assert!(mapper.translate(virt.add(PAGE)).is_none());
        assert!(flush.new_mappings.is_empty());
        assert_eq!(tables(&flush.unmapped), [0x2000, 0x3000]);
        assert!(pages(&flush.unmapped).is_empty());
        assert!(
            mapper.allocator().freed.is_empty(),
            "page tables wait for the shootdown"
        );
    }

    #[test]
    fn eager_mapping_rolls_back_pages_and_tables_after_a_partial_install() {
        let _serial = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        reset_memory();
        // Top-level table and the PDPT, PD and PT shared by page 0. Page 1 crosses a 2 MiB
        // boundary and needs a second PT, which has no frame.
        let mut alloc = TestAlloc::new(FIRST_FRAME, 4);
        // SAFETY: the emulated tables are empty and only this mapper uses them.
        let mut mapper =
            unsafe { PageMapper::create(TableKind::User, &mut alloc) }.expect("top-level table");
        let mut flush = RecordingFlush {
            new_mappings: Vec::new(),
            unmapped: Vec::new(),
        };
        let virt = VirtualAddress::new(0x1FF000);
        let result = physmap_run::map_run(
            &mut mapper,
            run(0x1FF000, DATA_PHYS, 2, true),
            flags(),
            &mut flush,
        );

        assert_eq!(result, Err(MapSpanError { page: 1 }));
        assert!(mapper.translate(virt).is_none(), "page 0 was undone");
        assert!(mapper.translate(virt.add(PAGE)).is_none());
        assert_eq!(flush.new_mappings, [0]);
        assert_eq!(pages(&flush.unmapped), [DATA_PHYS]);
        assert_eq!(tables(&flush.unmapped), [0x2000, 0x3000, 0x4000]);
        assert!(
            mapper.allocator().freed.is_empty(),
            "page tables wait for the shootdown"
        );
    }

    #[test]
    fn lazy_mapping_keeps_the_pages_installed_before_the_failure() {
        let _serial = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        reset_memory();
        let mut alloc = TestAlloc::new(FIRST_FRAME, 4);
        // SAFETY: the emulated tables are empty and only this mapper uses them.
        let mut mapper =
            unsafe { PageMapper::create(TableKind::User, &mut alloc) }.expect("top-level table");
        let mut flush = RecordingFlush {
            new_mappings: Vec::new(),
            unmapped: Vec::new(),
        };
        let virt = VirtualAddress::new(0x1FF000);
        let result = physmap_run::map_run(
            &mut mapper,
            run(0x1FF000, DATA_PHYS, 2, false),
            flags(),
            &mut flush,
        );

        assert_eq!(result, Ok(1));
        assert_eq!(
            mapper.translate(virt).map(|(p, _)| p.data()),
            Some(DATA_PHYS)
        );
        assert!(mapper.translate(virt.add(PAGE)).is_none());
        assert_eq!(flush.new_mappings, [0]);
        assert!(flush.unmapped.is_empty());
        assert!(mapper.allocator().freed.is_empty());
    }

    #[test]
    fn eager_mapping_installs_every_page_when_page_tables_fit() {
        let _serial = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        reset_memory();
        let mut alloc = TestAlloc::new(FIRST_FRAME, 4);
        // SAFETY: the emulated tables are empty and only this mapper uses them.
        let mut mapper =
            unsafe { PageMapper::create(TableKind::User, &mut alloc) }.expect("top-level table");
        let mut flush = RecordingFlush {
            new_mappings: Vec::new(),
            unmapped: Vec::new(),
        };
        let virt = VirtualAddress::new(0x1000_0000);
        let result = physmap_run::map_run(
            &mut mapper,
            run(0x1000_0000, DATA_PHYS, 2, true),
            flags(),
            &mut flush,
        );

        assert_eq!(result, Ok(2));
        assert_eq!(
            mapper.translate(virt).map(|(p, _)| p.data()),
            Some(DATA_PHYS)
        );
        assert_eq!(
            mapper.translate(virt.add(PAGE)).map(|(p, _)| p.data()),
            Some(DATA_PHYS + PAGE)
        );
        assert_eq!(flush.new_mappings, [0, 1]);
        assert!(flush.unmapped.is_empty());
    }
}
