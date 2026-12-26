//! Address arithmetic for page runs inside a reserved region.
//!
//! A reserved region (`super::Region`) is physically contiguous memory kept out of the frame
//! allocator for the kernel's life. A part of it, such as a host-visible trace ring
//! (`crate::trace::host`), can be borrowed as a physical grant, so its physical frame range
//! has to be checked against the region before it is mapped.

/// The physical address and page count of the `bytes` at byte `offset` inside a region that
/// starts at `base` and is `region_bytes` long, or `None` when any of these is not page
/// aligned, `bytes` is zero, or the range leaves the region or overflows an address.
pub(crate) fn range(
    base: usize,
    region_bytes: usize,
    offset: usize,
    bytes: usize,
    page_size: usize,
) -> Option<(usize, usize)> {
    if page_size == 0
        || !base.is_multiple_of(page_size)
        || !offset.is_multiple_of(page_size)
        || !bytes.is_multiple_of(page_size)
        || bytes == 0
    {
        return None;
    }
    let end = offset.checked_add(bytes)?;
    if end > region_bytes {
        return None;
    }
    let phys = base.checked_add(offset)?;
    let pages = bytes.checked_div(page_size)?;
    Some((phys, pages))
}

#[cfg(test)]
mod tests {
    use super::*;

    const PAGE: usize = 4096;

    #[test]
    fn page_runs_must_be_aligned_and_inside_the_region() {
        let base = 0x1000_0000;
        let region = 5 * PAGE;
        assert_eq!(range(base, region, 0, PAGE, PAGE), Some((base, 1)));
        assert_eq!(
            range(base, region, 2 * PAGE, 2 * PAGE, PAGE),
            Some((base + 2 * PAGE, 2))
        );
        assert_eq!(
            range(base, region, PAGE, region, PAGE),
            None,
            "past the end"
        );
        assert_eq!(range(base, region, 0, 0, PAGE), None);
        assert_eq!(range(base + 1, region, 0, PAGE, PAGE), None);
        assert_eq!(range(base, region, 1, PAGE, PAGE), None);
        assert_eq!(range(base, region, 0, PAGE + 1, PAGE), None);
        assert_eq!(range(base, region, 0, PAGE, 0), None);
        assert_eq!(range(base, region, usize::MAX, PAGE, PAGE), None);
        assert_eq!(
            range(usize::MAX - PAGE + 1, region, PAGE, PAGE, PAGE),
            None,
            "physical address overflow"
        );
    }
}
