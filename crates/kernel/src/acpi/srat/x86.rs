use simple_endian::{FromSlice, LittleEndian};

use crate::{
    acpi::srat::{Srat, SratEntry},
    cpu_set,
    numa::{self, NumaMemory, NumaNodeID},
};

#[inline(always)]
fn to_single_int(high: &[u8; 3], low: u8) -> u32 {
    let [high0, high1, high2] = *high;
    LittleEndian::<u32>::read_from_slice(&[low, high0, high1, high2])
        .expect("a proximity domain is a little-endian u32")
        .to_native()
}

pub fn init_srat(
    dom_node_map: &mut [Option<NumaNodeID>],
    cpus: &mut [Option<NumaNodeID>],
    memories: &mut [Option<NumaMemory>],
    srat: &Srat,
) {
    let mut cpu_count = 0;
    let mut memory_count = 0;

    srat.into_iter().for_each(|e| match e {
        SratEntry::LegacyProcessorLocalAffinity(legacy_processor_local_affinity) => {
            if legacy_processor_local_affinity.flags & 1 != 0 {
                cpu_count += 1
            }
        }
        SratEntry::MemoryAffinity(memory_affinity) => {
            if memory_affinity.flags & 1 != 0 && memory_affinity.flags & (1 << 1) == 0 {
                memory_count += 1
            }
        }

        SratEntry::ProcessorLocalAffinity(processor_local_affinity)
            if processor_local_affinity.flags & 1 != 0 =>
        {
            cpu_count += 1
        }
        _ => (),
    });

    assert!(
        memory_count <= numa::MAX_MEM_REGIONS,
        "Found {} memory blocks while only a maximum of {} are supported",
        memory_count,
        numa::MAX_DOMAINS
    );

    assert!(
        cpu_count <= cpu_set::MAX_CPU_COUNT,
        "Found more number of CPUs than supported"
    );

    let mut node_id = 0u32;
    let mut memory_id = 0u32;

    for affinity in srat {
        match affinity {
            SratEntry::LegacyProcessorLocalAffinity(legacy_processor_local_affinity) => {
                if legacy_processor_local_affinity.flags & 1 == 0 {
                    // processor disabled
                    continue;
                }
                let dom = to_single_int(
                    &legacy_processor_local_affinity.proximity_domain_high,
                    legacy_processor_local_affinity.proximity_domain_low,
                );
                if dom_node_map[dom as usize].is_none() {
                    dom_node_map[dom as usize] = Some(NumaNodeID::new(node_id).unwrap());
                    node_id += 1;
                }
                cpus[legacy_processor_local_affinity.apic_id as usize] = dom_node_map[dom as usize];
            }
            SratEntry::MemoryAffinity(memory_affinity) => {
                if memory_affinity.flags & 1 == 0 {
                    // memory is not enabled
                    continue;
                }
                if memory_affinity.flags & (1 << 1) != 0 {
                    // memory is hot-pluggable
                    continue;
                }
                let dom = memory_affinity.proximity_domain;
                let start = memory_affinity.base_address as usize;
                let length = memory_affinity.length as usize;
                if dom_node_map[dom as usize].is_none() {
                    dom_node_map[dom as usize] = Some(NumaNodeID::new(node_id).unwrap());
                    node_id += 1;
                }
                memories[memory_id as usize] = Some(numa::NumaMemory::new(
                    start,
                    length,
                    dom_node_map[dom as usize].unwrap(),
                ));
                memory_id += 1;
            }
            SratEntry::ProcessorLocalAffinity(processor_local_affinity) => {
                if processor_local_affinity.flags & 1 == 0 {
                    // processor disabled
                    continue;
                }
                let dom = processor_local_affinity.proximity_domain;
                if dom_node_map[dom as usize].is_none() {
                    dom_node_map[dom as usize] = Some(NumaNodeID::new(node_id).unwrap());
                    node_id += 1;
                }
                cpus[processor_local_affinity.x2apic_id as usize] = dom_node_map[dom as usize];
            }
            _ => continue,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::acpi::srat::test_srat_body;

    fn fixture_srat() -> Srat {
        let body: &'static [u8] = alloc::boxed::Box::leak(test_srat_body().into_boxed_slice());
        Srat::from_entries(body)
    }

    #[test]
    fn legacy_proximity_domain_uses_all_high_bytes() {
        assert_eq!(to_single_int(&[0x00, 0x01, 0x02], 0x03), 0x0201_0003);
        assert_eq!(to_single_int(&[0x00, 0x00, 0x00], 0x01), 1);
    }

    #[test]
    fn init_srat_maps_literal_entries_to_nodes_cpus_and_memory() {
        let srat = fixture_srat();
        let mut dom_node_map: [Option<NumaNodeID>; numa::MAX_DOMAINS] = [None; numa::MAX_DOMAINS];
        let mut cpus: [Option<NumaNodeID>; cpu_set::MAX_CPU_COUNT as usize] =
            [None; cpu_set::MAX_CPU_COUNT as usize];
        let mut memories: [Option<NumaMemory>; numa::MAX_MEM_REGIONS] =
            core::array::from_fn(|_| None);

        init_srat(&mut dom_node_map, &mut cpus, &mut memories, &srat);

        assert_eq!(dom_node_map[1].map(|id| id.get()), Some(0));
        assert_eq!(dom_node_map[3].map(|id| id.get()), Some(1));
        assert!(dom_node_map[4].is_none());
        assert!(dom_node_map[5].is_none());
        assert!(dom_node_map[6].is_none());

        assert_eq!(cpus[2].map(|id| id.get()), Some(0));
        assert_eq!(cpus[4].map(|id| id.get()), Some(1));
        assert!(cpus[6].is_none());

        let memory = memories[0].as_ref().expect("one memory region");
        assert_eq!(memory.start, 0x0000_0001_0000_1000u64 as usize);
        assert_eq!(memory.length, 0x0000_0002_0000_2000u64 as usize);
        assert_eq!(memory.node_id.get(), 0);
        assert!(memories[1].is_none());
    }
}
