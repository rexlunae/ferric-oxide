//! Host test for the host-visible trace ring mapping arithmetic (#378).
//!
//! The kernel borrows a host ring's physical pages from the reserved host-ring region when
//! a guest reader maps `kernel.trace/cpu/<n>`. This checks that the region slice for a
//! `RegionLayout`-shaped region yields the whole ring's page run, aligned and in bounds.

#[path = "../src/reserved/pages.rs"]
mod reserved_pages;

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
