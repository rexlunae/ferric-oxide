//! The ACPI System Resource Affinity Table (SRAT).
//!
//! See <https://uefi.org/htmlspecs/ACPI_Spec_6_4_html/05_ACPI_Software_Programming_Model/ACPI_Software_Programming_Model.html#system-resource-affinity-table-srat>.
//!
//! The table lists the proximity domain of each processor and memory region. All multi-byte
//! fields are little-endian; each fixed record layout is defined once with `simple_endian`'s
//! `Endianize` derive and converted to native Rust values when read.

use core::mem::offset_of;

use rmm::{Arch, BumpAllocator, FrameAllocator};
use simple_endian::{Endianize, FromSlice};
use spin::once::Once;

use crate::{
    acpi::{rxsdt::Rxsdt, sdt::Sdt, RXSDT_ENUM},
    cpu_set::MAX_CPU_COUNT,
    memory,
    numa::{self, NumaMemory, NumaNode, NumaNodeID},
};

#[cfg(target_arch = "x86_64")]
#[path = "x86.rs"]
mod arch;

/// Length of the reserved space after the standard SDT header, before subtables.
const SRAT_RESERVED_LEN: usize = 12;

#[repr(C)]
struct NumaInfo {
    dom_node_map: [Option<NumaNodeID>; numa::MAX_DOMAINS],
    cpus: [Option<NumaNodeID>; MAX_CPU_COUNT as usize],
    memories: [Option<NumaMemory>; numa::MAX_MEM_REGIONS],
    _nodes: [Option<NumaNode>; numa::MAX_DOMAINS],
}

pub struct Srat {
    entries: &'static [u8],
}

pub fn init<A: Arch>(
    allocator: &mut BumpAllocator<A>,
    map: &Once<&'static [Option<NumaNodeID>]>,
    once_cpus: &Once<&'static [Option<NumaNodeID>]>,
    mem: &Once<&'static [Option<NumaMemory>]>,
) {
    let numa_info = allocator
        .allocate(rmm::FrameCount::new(
            size_of::<NumaInfo>().div_ceil(A::PAGE_SIZE),
        ))
        .expect("Failed to allocate memory for storing NUMA info");

    let numa_info = crate::memory::RmmA::phys_to_virt(numa_info).data() as *mut NumaInfo;
    let NumaInfo {
        dom_node_map,
        cpus,
        memories,
        _nodes: _,
    } = unsafe { &mut *numa_info };

    dom_node_map.fill(None);
    cpus.fill(None);
    memories.fill(None);

    if let Some(rxsdt) = RXSDT_ENUM.get() {
        for sdt_addr in rxsdt.iter() {
            let sdt = unsafe { &*(memory::RmmA::phys_to_virt(sdt_addr).data() as *const Sdt) };
            if &sdt.signature == b"SRAT" {
                arch::init_srat(dom_node_map, cpus, memories, &Srat::new(sdt));
                map.call_once(|| dom_node_map);
                once_cpus.call_once(|| cpus);
                mem.call_once(|| memories);
                return;
            }
        }
    }
}

impl Srat {
    pub fn new(sdt: &'static Sdt) -> Self {
        let entries = sdt.data_address() as *const u8;
        let len = sdt.data_len();
        // SAFETY: the SDT header is mapped for the kernel's lifetime and its length covers the
        // bytes that follow the standard header, which the kernel never mutates.
        let entries = unsafe { core::slice::from_raw_parts(entries, len) };
        Self { entries }
    }

    #[cfg(test)]
    fn from_entries(entries: &'static [u8]) -> Self {
        Self { entries }
    }
}

impl<'a> IntoIterator for &'a Srat {
    type Item = SratEntry;

    type IntoIter = SratIter<'a>;

    fn into_iter(self) -> Self::IntoIter {
        SratIter {
            i: SRAT_RESERVED_LEN,
            srat: self,
        }
    }
}

pub struct SratIter<'a> {
    i: usize,
    srat: &'a Srat,
}

impl<'a> Iterator for SratIter<'a> {
    type Item = SratEntry;

    fn next(&mut self) -> Option<Self::Item> {
        while self.i < self.srat.entries.len() {
            let bytes = self.srat.entries.get(self.i..)?;
            let kind = *bytes.first()?;
            let entry_len = usize::from(*bytes.get(1)?);

            let entry = match kind {
                0 => {
                    assert!(entry_len == size_of::<LegacyProcessorLocalAffinity>() + 2);
                    SratEntry::LegacyProcessorLocalAffinity(LegacyProcessorLocalAffinity::read(
                        bytes.get(2..)?,
                    )?)
                }
                1 => {
                    assert!(entry_len == size_of::<MemoryAffinity>() + 10);
                    SratEntry::MemoryAffinity(MemoryAffinity::read(bytes.get(2..)?)?)
                }
                2 => {
                    assert!(entry_len == size_of::<ProcessorLocalAffinity>() + 8);
                    SratEntry::ProcessorLocalAffinity(ProcessorLocalAffinity::read(
                        bytes.get(4..)?,
                    )?)
                }
                3 => {
                    assert!(entry_len == size_of::<GiccAffinity>() + 2);
                    SratEntry::GiccAffinity(GiccAffinity::read(bytes.get(2..)?)?)
                }
                // ignore GIC ITS Affinity and Generic Initiator Affinity
                _ => {
                    self.i += entry_len;
                    continue;
                }
            };
            self.i += entry_len;
            return Some(entry);
        }
        None
    }
}

#[derive(Debug, Clone, Copy)]
#[expect(clippy::enum_variant_names)]
pub enum SratEntry {
    LegacyProcessorLocalAffinity(LegacyProcessorLocalAffinity),
    MemoryAffinity(MemoryAffinity),
    ProcessorLocalAffinity(ProcessorLocalAffinity),
    GiccAffinity(GiccAffinity),
    // unimplemented: Gic Its Affinity and Generic Initiator Affinity
    // our current focus is only on memory and cpus
}

/// For legacy xAPIC systems.
#[repr(C, packed)]
#[derive(Clone, Copy, Debug, Endianize)]
#[endian(le)]
pub struct LegacyProcessorLocalAffinity {
    proximity_domain_low: u8,
    apic_id: u8,
    flags: u32,
    sapic_id: u8,
    proximity_domain_high: [u8; 3],
    clock_domain: u32,
}

/// A memory region in a proximity domain.
#[repr(C, packed)]
#[derive(Clone, Copy, Debug, Endianize)]
#[endian(le)]
pub struct MemoryAffinity {
    proximity_domain: u32,
    _reserved0: u16,
    base_address: u64,
    length: u64,
    _reserved1: u32,
    flags: u32,
}

/// For x2APIC systems.
#[repr(C, packed)]
#[derive(Clone, Copy, Debug, Endianize)]
#[endian(le)]
pub struct ProcessorLocalAffinity {
    proximity_domain: u32,
    x2apic_id: u32,
    flags: u32,
    clock_domain: u32,
}

/// A GICC processor affinity record.
#[repr(C, packed)]
#[derive(Clone, Copy, Debug, Endianize)]
#[endian(le)]
pub struct GiccAffinity {
    proximity_domain: u32,
    processor_uid: u32,
    flags: u32,
    clock_domain: u32,
}

impl LegacyProcessorLocalAffinity {
    fn read(bytes: &[u8]) -> Option<Self> {
        let bytes = bytes.get(..size_of::<LegacyProcessorLocalAffinityWire>())?;
        Some(
            LegacyProcessorLocalAffinityWire {
                proximity_domain_low: wire_field(
                    bytes,
                    offset_of!(LegacyProcessorLocalAffinityWire, proximity_domain_low),
                )?,
                apic_id: wire_field(bytes, offset_of!(LegacyProcessorLocalAffinityWire, apic_id))?,
                flags: wire_field(bytes, offset_of!(LegacyProcessorLocalAffinityWire, flags))?,
                sapic_id: wire_field(
                    bytes,
                    offset_of!(LegacyProcessorLocalAffinityWire, sapic_id),
                )?,
                proximity_domain_high: wire_bytes(
                    bytes,
                    offset_of!(LegacyProcessorLocalAffinityWire, proximity_domain_high),
                )?,
                clock_domain: wire_field(
                    bytes,
                    offset_of!(LegacyProcessorLocalAffinityWire, clock_domain),
                )?,
            }
            .into(),
        )
    }
}

impl MemoryAffinity {
    fn read(bytes: &[u8]) -> Option<Self> {
        let bytes = bytes.get(..size_of::<MemoryAffinityWire>())?;
        Some(
            MemoryAffinityWire {
                proximity_domain: wire_field(
                    bytes,
                    offset_of!(MemoryAffinityWire, proximity_domain),
                )?,
                _reserved0: wire_field(bytes, offset_of!(MemoryAffinityWire, _reserved0))?,
                base_address: wire_field(bytes, offset_of!(MemoryAffinityWire, base_address))?,
                length: wire_field(bytes, offset_of!(MemoryAffinityWire, length))?,
                _reserved1: wire_field(bytes, offset_of!(MemoryAffinityWire, _reserved1))?,
                flags: wire_field(bytes, offset_of!(MemoryAffinityWire, flags))?,
            }
            .into(),
        )
    }
}

impl ProcessorLocalAffinity {
    fn read(bytes: &[u8]) -> Option<Self> {
        let bytes = bytes.get(..size_of::<ProcessorLocalAffinityWire>())?;
        Some(
            ProcessorLocalAffinityWire {
                proximity_domain: wire_field(
                    bytes,
                    offset_of!(ProcessorLocalAffinityWire, proximity_domain),
                )?,
                x2apic_id: wire_field(bytes, offset_of!(ProcessorLocalAffinityWire, x2apic_id))?,
                flags: wire_field(bytes, offset_of!(ProcessorLocalAffinityWire, flags))?,
                clock_domain: wire_field(
                    bytes,
                    offset_of!(ProcessorLocalAffinityWire, clock_domain),
                )?,
            }
            .into(),
        )
    }
}

impl GiccAffinity {
    fn read(bytes: &[u8]) -> Option<Self> {
        let bytes = bytes.get(..size_of::<GiccAffinityWire>())?;
        Some(
            GiccAffinityWire {
                proximity_domain: wire_field(
                    bytes,
                    offset_of!(GiccAffinityWire, proximity_domain),
                )?,
                processor_uid: wire_field(bytes, offset_of!(GiccAffinityWire, processor_uid))?,
                flags: wire_field(bytes, offset_of!(GiccAffinityWire, flags))?,
                clock_domain: wire_field(bytes, offset_of!(GiccAffinityWire, clock_domain))?,
            }
            .into(),
        )
    }
}

/// Reads one endian-wrapped field from its offset in a fixed record.
fn wire_field<T: FromSlice>(bytes: &[u8], offset: usize) -> Option<T> {
    T::read_from_slice(bytes.get(offset..)?).ok()
}

/// Reads a fixed-size raw byte array (already endian-independent) from its offset.
fn wire_bytes<const N: usize>(bytes: &[u8], offset: usize) -> Option<[u8; N]> {
    bytes.get(offset..)?.get(..N)?.try_into().ok()
}

const _: () = {
    assert!(size_of::<LegacyProcessorLocalAffinity>() == 14);
    assert!(size_of::<LegacyProcessorLocalAffinityWire>() == 14);
    assert!(size_of::<MemoryAffinity>() == 30);
    assert!(size_of::<MemoryAffinityWire>() == 30);
    assert!(size_of::<ProcessorLocalAffinity>() == 16);
    assert!(size_of::<ProcessorLocalAffinityWire>() == 16);
    assert!(size_of::<GiccAffinity>() == 16);
    assert!(size_of::<GiccAffinityWire>() == 16);
};

#[cfg(test)]
const TEST_SRAT_RESERVED: [u8; SRAT_RESERVED_LEN] = [0x5A; SRAT_RESERVED_LEN];

/// ACPI 6.4 SRAT Processor Local APIC/SAPIC Affinity (type 0), 16 bytes: proximity
/// domain 1, APIC ID 2, enabled, local SAPIC ID 0x22, clock domain 0x12345678.
#[cfg(test)]
const TEST_LEGACY_PROCESSOR_ENTRY: [u8; 16] = [
    0x00, 0x10, // type 0, length 16
    0x01, // proximity domain low
    0x02, // APIC ID
    0x01, 0x00, 0x00, 0x00, // flags: enabled
    0x22, // local SAPIC ID
    0x00, 0x00, 0x00, // proximity domain high
    0x78, 0x56, 0x34, 0x12, // clock domain
];

/// ACPI 6.4 SRAT Memory Affinity (type 1), 40 bytes: proximity domain 1, base
/// address 0x0000_0001_0000_1000, length 0x0000_0002_0000_2000, enabled.
#[cfg(test)]
const TEST_MEMORY_ENTRY: [u8; 40] = [
    0x01, 0x28, // type 1, length 40
    0x01, 0x00, 0x00, 0x00, // proximity domain 1
    0xAA, 0x55, // reserved
    0x00, 0x10, 0x00, 0x00, // base address low: 0x0000_1000
    0x01, 0x00, 0x00, 0x00, // base address high: 0x0000_0001
    0x00, 0x20, 0x00, 0x00, // length low: 0x0000_2000
    0x02, 0x00, 0x00, 0x00, // length high: 0x0000_0002
    0x00, 0x00, 0x00, 0x00, // reserved
    0x01, 0x00, 0x00, 0x00, // flags: enabled
    0x00, 0x00, 0x00, 0x00, // trailing reserved
    0x00, 0x00, 0x00, 0x00, // trailing reserved
];

/// ACPI 6.4 SRAT Processor Local x2APIC Affinity (type 2), 24 bytes: proximity
/// domain 3, x2APIC ID 4, enabled, clock domain 0x1234.
#[cfg(test)]
const TEST_X2APIC_ENTRY: [u8; 24] = [
    0x02, 0x18, // type 2, length 24
    0xA5, 0x5A, // header reserved
    0x03, 0x00, 0x00, 0x00, // proximity domain 3
    0x04, 0x00, 0x00, 0x00, // x2APIC ID 4
    0x01, 0x00, 0x00, 0x00, // flags: enabled
    0x34, 0x12, 0x00, 0x00, // clock domain 0x1234
    0xDE, 0xAD, 0xBE, 0xEF, // trailing reserved
];

/// ACPI 6.4 SRAT GICC Affinity (type 3), 18 bytes: proximity domain 4, processor
/// UID 5, enabled, clock domain 0x4321.
#[cfg(test)]
const TEST_GICC_ENTRY: [u8; 18] = [
    0x03, 0x12, // type 3, length 18
    0x04, 0x00, 0x00, 0x00, // proximity domain 4
    0x05, 0x00, 0x00, 0x00, // processor UID 5
    0x01, 0x00, 0x00, 0x00, // flags: enabled
    0x21, 0x43, 0x00, 0x00, // clock domain 0x4321
];

/// A disabled Processor Local APIC/SAPIC Affinity (type 0): proximity domain 5,
/// APIC ID 6, flags 0.
#[cfg(test)]
const TEST_DISABLED_LEGACY_PROCESSOR_ENTRY: [u8; 16] = [
    0x00, 0x10, // type 0, length 16
    0x05, // proximity domain low
    0x06, // APIC ID
    0x00, 0x00, 0x00, 0x00, // flags: disabled
    0x00, // local SAPIC ID
    0x00, 0x00, 0x00, // proximity domain high
    0x00, 0x00, 0x00, 0x00, // clock domain
];

/// A hot-pluggable Memory Affinity (type 1): proximity domain 6, flags 3.
#[cfg(test)]
const TEST_HOTPLUG_MEMORY_ENTRY: [u8; 40] = [
    0x01, 0x28, // type 1, length 40
    0x06, 0x00, 0x00, 0x00, // proximity domain 6
    0x00, 0x00, // reserved
    0x00, 0x10, 0x00, 0x00, // base address low
    0x00, 0x00, 0x00, 0x00, // base address high
    0x00, 0x20, 0x00, 0x00, // length low
    0x00, 0x00, 0x00, 0x00, // length high
    0x00, 0x00, 0x00, 0x00, // reserved
    0x03, 0x00, 0x00, 0x00, // flags: enabled and hot-pluggable
    0x00, 0x00, 0x00, 0x00, // trailing reserved
    0x00, 0x00, 0x00, 0x00, // trailing reserved
];

/// An unknown SRAT entry (type 4), followed by 6 filler bytes that the iterator
/// must skip by the declared length.
#[cfg(test)]
const TEST_UNKNOWN_ENTRY: [u8; 8] = [0x04, 0x08, 0xDE, 0xAD, 0xBE, 0xEF, 0xCA, 0xFE];

#[cfg(test)]
fn test_srat_body() -> alloc::vec::Vec<u8> {
    let mut body = alloc::vec![0x5A; SRAT_RESERVED_LEN];
    body.extend_from_slice(&TEST_LEGACY_PROCESSOR_ENTRY);
    body.extend_from_slice(&TEST_MEMORY_ENTRY);
    body.extend_from_slice(&TEST_X2APIC_ENTRY);
    body.extend_from_slice(&TEST_GICC_ENTRY);
    body.extend_from_slice(&TEST_DISABLED_LEGACY_PROCESSOR_ENTRY);
    body.extend_from_slice(&TEST_HOTPLUG_MEMORY_ENTRY);
    body.extend_from_slice(&TEST_UNKNOWN_ENTRY);
    body
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture_srat() -> Srat {
        let body: &'static [u8] = alloc::boxed::Box::leak(test_srat_body().into_boxed_slice());
        Srat::from_entries(body)
    }

    #[test]
    fn reads_literal_legacy_processor_affinity_record() {
        let record = LegacyProcessorLocalAffinity::read(&TEST_LEGACY_PROCESSOR_ENTRY[2..])
            .expect("legacy processor affinity record");
        let proximity_domain_low = record.proximity_domain_low;
        let apic_id = record.apic_id;
        let flags = record.flags;
        let sapic_id = record.sapic_id;
        let proximity_domain_high = record.proximity_domain_high;
        let clock_domain = record.clock_domain;
        assert_eq!(proximity_domain_low, 0x01);
        assert_eq!(apic_id, 0x02);
        assert_eq!(flags, 0x1);
        assert_eq!(sapic_id, 0x22);
        assert_eq!(proximity_domain_high, [0x00, 0x00, 0x00]);
        assert_eq!(clock_domain, 0x1234_5678);
    }

    #[test]
    fn reads_legacy_processor_high_proximity_bytes() {
        let payload = [
            0x03, 0x07, 0x01, 0x00, 0x00, 0x00, 0x22, 0x00, 0x01, 0x02, 0x78, 0x56, 0x34, 0x12,
        ];
        let record =
            LegacyProcessorLocalAffinity::read(&payload).expect("legacy processor affinity record");
        let proximity_domain_high = record.proximity_domain_high;
        assert_eq!(proximity_domain_high, [0x00, 0x01, 0x02]);
    }

    #[test]
    fn reads_literal_memory_affinity_record() {
        let record = MemoryAffinity::read(&TEST_MEMORY_ENTRY[2..]).expect("memory affinity record");
        let proximity_domain = record.proximity_domain;
        let base_address = record.base_address;
        let length = record.length;
        let flags = record.flags;
        assert_eq!(proximity_domain, 1);
        assert_eq!(base_address, 0x0000_0001_0000_1000);
        assert_eq!(length, 0x0000_0002_0000_2000);
        assert_eq!(flags, 1);
    }

    #[test]
    fn reads_literal_x2apic_processor_affinity_record() {
        let record = ProcessorLocalAffinity::read(&TEST_X2APIC_ENTRY[4..])
            .expect("x2APIC processor affinity record");
        let proximity_domain = record.proximity_domain;
        let x2apic_id = record.x2apic_id;
        let flags = record.flags;
        let clock_domain = record.clock_domain;
        assert_eq!(proximity_domain, 3);
        assert_eq!(x2apic_id, 4);
        assert_eq!(flags, 1);
        assert_eq!(clock_domain, 0x1234);
    }

    #[test]
    fn reads_literal_gicc_affinity_record() {
        let record = GiccAffinity::read(&TEST_GICC_ENTRY[2..]).expect("GICC affinity record");
        let proximity_domain = record.proximity_domain;
        let processor_uid = record.processor_uid;
        let flags = record.flags;
        let clock_domain = record.clock_domain;
        assert_eq!(proximity_domain, 4);
        assert_eq!(processor_uid, 5);
        assert_eq!(flags, 1);
        assert_eq!(clock_domain, 0x4321);
    }

    #[test]
    fn srat_iterator_parses_literal_records_and_skips_unknown() {
        let srat = fixture_srat();
        let mut entries = srat.into_iter();

        match entries.next().expect("legacy entry") {
            SratEntry::LegacyProcessorLocalAffinity(record) => {
                let flags = record.flags;
                let apic_id = record.apic_id;
                let domain = record.proximity_domain_low;
                assert_eq!(flags, 1);
                assert_eq!(apic_id, 2);
                assert_eq!(domain, 1);
            }
            other => panic!("unexpected SRAT entry: {other:?}"),
        }

        match entries.next().expect("memory entry") {
            SratEntry::MemoryAffinity(record) => {
                let flags = record.flags;
                let domain = record.proximity_domain;
                let base = record.base_address;
                assert_eq!(flags, 1);
                assert_eq!(domain, 1);
                assert_eq!(base, 0x0000_0001_0000_1000);
            }
            other => panic!("unexpected SRAT entry: {other:?}"),
        }

        match entries.next().expect("x2APIC entry") {
            SratEntry::ProcessorLocalAffinity(record) => {
                let x2apic_id = record.x2apic_id;
                let domain = record.proximity_domain;
                assert_eq!(x2apic_id, 4);
                assert_eq!(domain, 3);
            }
            other => panic!("unexpected SRAT entry: {other:?}"),
        }

        match entries.next().expect("GICC entry") {
            SratEntry::GiccAffinity(record) => {
                let processor_uid = record.processor_uid;
                let domain = record.proximity_domain;
                assert_eq!(processor_uid, 5);
                assert_eq!(domain, 4);
            }
            other => panic!("unexpected SRAT entry: {other:?}"),
        }

        match entries.next().expect("disabled legacy entry") {
            SratEntry::LegacyProcessorLocalAffinity(record) => {
                let flags = record.flags;
                let apic_id = record.apic_id;
                let domain = record.proximity_domain_low;
                assert_eq!(flags, 0);
                assert_eq!(apic_id, 6);
                assert_eq!(domain, 5);
            }
            other => panic!("unexpected SRAT entry: {other:?}"),
        }

        match entries.next().expect("hot-pluggable memory entry") {
            SratEntry::MemoryAffinity(record) => {
                let flags = record.flags;
                let domain = record.proximity_domain;
                assert_eq!(flags, 3);
                assert_eq!(domain, 6);
            }
            other => panic!("unexpected SRAT entry: {other:?}"),
        }

        assert!(entries.next().is_none());
    }

    #[test]
    fn record_reads_reject_short_slices() {
        assert!(LegacyProcessorLocalAffinity::read(&[0u8; 13]).is_none());
        assert!(MemoryAffinity::read(&[0u8; 29]).is_none());
        assert!(ProcessorLocalAffinity::read(&[0u8; 15]).is_none());
        assert!(GiccAffinity::read(&[0u8; 15]).is_none());
    }
}
