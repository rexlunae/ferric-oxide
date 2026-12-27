extern crate std;

use super::*;
use crate::wire::{self, record};
use std::{vec, vec::Vec};

record!(
    /// One 16-byte memory reservation entry: address and size (Devicetree Specification
    /// v0.4, section 5.3.1).
    ReservationEntry,
    ReservationEntryWire,
    16,
    {
        address: u64,
        size: u64,
    }
);

record!(
    /// A 4-byte structure-block token (Devicetree Specification v0.4, section 5.4.1).
    StructureToken,
    StructureTokenWire,
    4,
    {
        value: u32,
    }
);

record!(
    /// The fixed 8-byte property-record header: value length and strings-block offset.
    PropertyHeader,
    PropertyHeaderWire,
    8,
    {
        len: u32,
        nameoff: u32,
    }
);

const FIRMWARE: &[u8] = include_bytes!("../testdata/firmware.dtb");
const MMIO: &[u8] = include_bytes!("../../kernel/src/dtb/testdata/mmio.dtb");

fn header(data: &[u8]) -> Header {
    Header::read(data).unwrap()
}

fn change_property(data: &mut [u8], path: &str, name: &str, value: &[u8]) {
    let tree = Tree::new(data).unwrap();
    let original = tree.find_node(path).unwrap().property(name).unwrap().value;
    assert_eq!(original.len(), value.len());
    let start = original.as_ptr() as usize - data.as_ptr() as usize;
    data[start..start + value.len()].copy_from_slice(value);
}

#[test]
fn resolves_console_alias_and_parameters() {
    let tree = Tree::new(FIRMWARE).unwrap();
    let console = tree.chosen().stdout().unwrap();
    assert_eq!(console.node().name, "serial@200");
    assert_eq!(console.params(), Some("115200n8"));
    assert_eq!(tree.chosen().bootargs(), Some("TEST=1"));
    assert_eq!(tree.root().model(), "Ferric DT regression fixture");
    let direct = Tree::new(MMIO).unwrap();
    assert_eq!(direct.chosen().stdout().unwrap().params(), Some("115200n8"));
}

#[test]
fn resolves_compatible_lists_and_interrupt_phandles() {
    let tree = Tree::new(FIRMWARE).unwrap();
    let uart = tree.find_compatible(&["arm,primecell"]).unwrap();
    assert_eq!(
        uart.property("clock-names")
            .unwrap()
            .iter_str()
            .collect::<Vec<_>>(),
        vec!["apb_pclk", "uartclk"]
    );
    let controller = uart.interrupt_parent().unwrap();
    assert!(controller.same_node(tree.find_phandle(1).unwrap()));
    assert_eq!(controller.interrupt_cells(), Some(3));
    assert!(tree.find_phandle(2).is_none());
}

#[test]
fn retains_cpu_unit_addresses_and_zero_size_cells() {
    let tree = Tree::new(FIRMWARE).unwrap();
    let cpus = tree.cpus().collect::<Vec<_>>();
    assert_eq!(cpus.len(), 2);
    assert_eq!(cpus[1].name, "cpu@100");
    let region = cpus[1].reg().unwrap().next().unwrap();
    assert_eq!(region.starting_address as usize, 0x100);
    assert_eq!(region.size, None);
    assert!(!cpus[0].same_node(cpus[1]));
    let copy = FIRMWARE.to_vec();
    assert!(!cpus[0].same_node(Tree::new(&copy).unwrap().cpus().next().unwrap()));
}

#[test]
fn defaults_each_cell_width_independently() {
    let tree = Tree::new(FIRMWARE).unwrap();
    let node = tree.find_node("/partial-cells/device@200").unwrap();
    let reg = node.reg().unwrap().next().unwrap();
    assert_eq!(reg.starting_address as usize, 0x200);
    assert_eq!(reg.size, Some(0x20));
}

#[test]
fn retains_three_cell_pci_range_addresses() {
    let tree = Tree::new(FIRMWARE).unwrap();
    let range = tree
        .find_node("/pci")
        .unwrap()
        .ranges()
        .unwrap()
        .next()
        .unwrap();
    assert_eq!(range.child_bus_address_hi, 0x02000000);
    assert_eq!(range.child_bus_address, 0);
    assert_eq!(range.parent_bus_address, 0x40000000);
    assert_eq!(range.size, 0x1000);
}

#[test]
fn translates_nested_and_identity_buses_with_exact_bounds() {
    let tree = Tree::new(MMIO).unwrap();
    for (path, expected) in [
        ("/soc/bus@1000/serial@200", Some(0x1200)),
        ("/soc/bus@1000/device@ff0", Some(0x1ff0)),
        ("/soc/bus@1000/device@ff1", None),
        ("/identity-bus/device@3000", Some(0x3000)),
    ] {
        let node = tree.find_node(path).unwrap();
        let region = node.reg().unwrap().next().unwrap();
        assert_eq!(tree.translate_mmio_address(node, &region), expected);
    }
}

#[test]
fn rejects_foreign_nodes_missing_mappings_and_address_overflow() {
    let tree = Tree::new(FIRMWARE).unwrap();
    let node = tree.find_node("/partial-cells/device@200").unwrap();
    let reg = node.reg().unwrap().next().unwrap();
    assert_eq!(tree.translate_mmio_address(node, &reg), None);
    let foreign = Tree::new(MMIO).unwrap();
    assert_eq!(foreign.translate_mmio_address(node, &reg), None);
    let direct = tree.find_node("/intc").unwrap();
    assert_eq!(
        tree.translate_mmio_address(
            direct,
            &MemoryRegion {
                starting_address: usize::MAX as *const u8,
                size: Some(2)
            }
        ),
        None
    );
}

#[test]
fn rejects_zero_overflowing_and_truncated_cell_encodings() {
    for count in [0u32, 4, u32::MAX] {
        let mut data = FIRMWARE.to_vec();
        change_property(
            &mut data,
            "/soc/bus@1000",
            "#address-cells",
            &wire::be32(count),
        );
        change_property(&mut data, "/soc/bus@1000", "#size-cells", &wire::be32(0));
        let tree = Tree::new(&data).unwrap();
        assert!(
            tree.find_node("/soc/bus@1000/serial@200")
                .unwrap()
                .reg()
                .is_none()
        );
        assert!(tree.find_node("/soc/bus@1000").unwrap().ranges().is_none());
    }
    let mut data = FIRMWARE.to_vec();
    change_property(&mut data, "/soc/bus@1000", "#size-cells", &wire::be32(2));
    let tree = Tree::new(&data).unwrap();
    assert!(
        tree.find_node("/soc/bus@1000/serial@200")
            .unwrap()
            .reg()
            .is_none()
    );
}

#[test]
fn rejects_truncated_headers_and_invalid_block_extents() {
    for end in 0..HEADER_SIZE {
        assert!(Tree::new(&FIRMWARE[..end]).is_err());
    }
    type HeaderMutation = fn(&mut Header);
    let cases: [(&str, HeaderMutation); 8] = [
        ("totalsize inside header", |h| h.totalsize = 39),
        ("totalsize max", |h| h.totalsize = u32::MAX),
        ("off_dt_struct max", |h| h.off_dt_struct = u32::MAX),
        ("off_dt_strings max", |h| h.off_dt_strings = u32::MAX),
        ("size_dt_strings max", |h| h.size_dt_strings = u32::MAX),
        ("size_dt_struct max", |h| h.size_dt_struct = u32::MAX),
        ("off_dt_struct inside header", |h| h.off_dt_struct = 41),
        ("off_dt_strings inside header", |h| h.off_dt_strings = 40),
    ];
    for (name, mutate) in cases {
        let mut data = FIRMWARE.to_vec();
        let mut mutated = header(&data);
        mutate(&mut mutated);
        data[..HEADER_SIZE].copy_from_slice(&mutated.bytes());
        assert!(Tree::new(&data).is_err(), "{name}");
    }
}

#[test]
fn rejects_malformed_structure_and_property_names() {
    let mut data = FIRMWARE.to_vec();
    let structure = header(&data).off_dt_struct as usize;
    data[structure..structure + 4].copy_from_slice(&StructureToken { value: 0xffff }.bytes());
    assert!(Tree::new(&data).is_err());
    let mut data = FIRMWARE.to_vec();
    let strings = header(&data).off_dt_strings as usize;
    data[strings] = 0xff;
    assert!(Tree::new(&data).is_err());
}

#[test]
fn rejects_node_names_containing_a_slash() {
    // `Tree::new` rejects a non-root node whose parsed name contains a slash;
    // corrupt the name in the structure block without changing its length or the
    // following null terminator, so only the name validation can reject it.
    let mut data = FIRMWARE.to_vec();
    let tree = Tree::new(&data).unwrap();
    let name = tree.find_node("/soc/bus@1000").unwrap().name;
    assert!(!name.contains('/'));
    assert!(!name.is_empty());
    let offset = name.as_ptr() as usize - data.as_ptr() as usize;
    assert!(offset + name.len() < data.len());
    // Replace the first byte of the name with a slash byte; `bus@1000` is ASCII,
    // so the replacement keeps the name's byte length unchanged.
    data[offset] = b'/';
    match Tree::new(&data) {
        Err(Error::Parse(_)) => {}
        other => panic!("a node name containing '/' must be rejected, got {other:?}"),
    }
}

#[test]
fn validates_strings_and_borrows_only_the_declared_blob() {
    assert!(
        Property {
            name: "x",
            value: b"missing terminator"
        }
        .as_str()
        .is_none()
    );
    assert!(
        Property {
            name: "x",
            value: b"\xff\0"
        }
        .as_str()
        .is_none()
    );
    assert!(
        Property {
            name: "x",
            value: &[0; 3]
        }
        .as_usize()
        .is_none()
    );
    let mut data = FIRMWARE.to_vec();
    data.extend_from_slice(&[0xde, 0xad]);
    let tree = Tree::new(&data).unwrap();
    assert_eq!(tree.total_size(), FIRMWARE.len());
    assert_eq!(tree.raw_data(), FIRMWARE);
}

#[test]
fn root_identity_survives_lookup_and_parent_views() {
    let tree = Tree::new(FIRMWARE).unwrap();
    let root = tree.root();
    assert!(root.same_node(tree.find_node("/").unwrap()));
    assert!(root.same_node(tree.find_node("/soc").unwrap().parent().unwrap()));
    let copied = FIRMWARE.to_vec();
    assert!(!root.same_node(Tree::new(&copied).unwrap().root()));
}

#[test]
fn leaves_reservation_map_policy_to_the_consumer() {
    let mut data = MMIO.to_vec();
    let mut header = header(&data);
    let original_map = header.off_mem_rsvmap as usize;
    let structure = header.off_dt_struct as usize;
    let entry = ReservationEntry::read(&data[original_map..original_map + 16]).unwrap();
    let new_map = structure - 16;
    data[new_map..structure].copy_from_slice(&entry.bytes());
    header.off_mem_rsvmap = u32::try_from(new_map).unwrap();
    data[..HEADER_SIZE].copy_from_slice(&header.bytes());
    // An unterminated reservation map does not invalidate the tree structure.
    // The kernel's independently bounded scanner handles this format error.
    let tree = Tree::new(&data).unwrap();
    assert_eq!(tree.chosen().stdout().unwrap().node().name, "serial@200");
    assert_eq!(&tree.raw_data()[new_map..structure], &entry.bytes());
}

#[test]
fn literal_fdt_header_bytes_decode_and_encode() {
    let fixture = [
        0xd0, 0x0d, 0xfe, 0xed, // magic 0xd00dfeed
        0x00, 0x00, 0x04, 0xeb, // totalsize 0x4eb
        0x00, 0x00, 0x00, 0x48, // off_dt_struct 0x48
        0x00, 0x00, 0x04, 0x20, // off_dt_strings 0x420
        0x00, 0x00, 0x00, 0x28, // off_mem_rsvmap 0x28
        0x00, 0x00, 0x00, 0x11, // version 17
        0x00, 0x00, 0x00, 0x10, // last_comp_version 16
        0x00, 0x00, 0x00, 0x00, // boot_cpuid_phys 0
        0x00, 0x00, 0x00, 0xcb, // size_dt_strings 0xcb
        0x00, 0x00, 0x03, 0xd8, // size_dt_struct 0x3d8
    ];
    let header = Header::read(&fixture).unwrap();
    assert_eq!(
        header,
        Header {
            magic: 0xd00d_feed,
            totalsize: 0x4eb,
            off_dt_struct: 0x48,
            off_dt_strings: 0x420,
            off_mem_rsvmap: 0x28,
            version: 17,
            last_comp_version: 16,
            boot_cpuid_phys: 0,
            size_dt_strings: 0xcb,
            size_dt_struct: 0x3d8,
        }
    );
    assert_eq!(header.bytes(), fixture);
    assert_eq!(&FIRMWARE[..HEADER_SIZE], &fixture);
    assert!(Header::read(&fixture[..HEADER_SIZE - 1]).is_none());
}

#[test]
fn literal_reservation_entry_bytes_decode_and_encode() {
    let fixture = [
        0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88, // address 0x1122_3344_5566_7788
        0x99, 0xaa, 0xbb, 0xcc, 0xdd, 0xee, 0xff, 0x00, // size 0x99aa_bbcc_ddee_ff00
    ];
    let entry = ReservationEntry::read(&fixture).unwrap();
    assert_eq!(
        entry,
        ReservationEntry {
            address: 0x1122_3344_5566_7788,
            size: 0x99aa_bbcc_ddee_ff00,
        }
    );
    assert_eq!(entry.bytes(), fixture);
    assert!(ReservationEntry::read(&fixture[..15]).is_none());
}

#[test]
fn literal_structure_token_bytes_decode_and_encode() {
    for (fixture, value) in [
        ([0x00, 0x00, 0x00, 0x01], 1), // FDT_BEGIN_NODE
        ([0x00, 0x00, 0x00, 0x02], 2), // FDT_END_NODE
        ([0x00, 0x00, 0x00, 0x03], 3), // FDT_PROP
        ([0x00, 0x00, 0x00, 0x04], 4), // FDT_NOP
        ([0x00, 0x00, 0x00, 0x09], 9), // FDT_END
    ] {
        let token = StructureToken::read(&fixture).unwrap();
        assert_eq!(token.value, value);
        assert_eq!(token.bytes(), fixture);
    }
    assert!(StructureToken::read(&[0x00, 0x00, 0x00]).is_none());
}

#[test]
fn literal_property_header_bytes_decode_and_encode() {
    let fixture = [
        0x00, 0x00, 0x00, 0x18, // value length 24
        0x00, 0x00, 0x00, 0x14, // strings offset 20
    ];
    let property = PropertyHeader::read(&fixture).unwrap();
    assert_eq!(
        property,
        PropertyHeader {
            len: 0x18,
            nameoff: 0x14,
        }
    );
    assert_eq!(property.bytes(), fixture);
    assert!(PropertyHeader::read(&fixture[..7]).is_none());
}
