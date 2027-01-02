//! Hand-built AML fixtures and `_PRT` decoding tests.

use alloc::vec;
use alloc::vec::Vec;

use super::{Error, Pin, PrtTable, RootBridgeHid, Route};

// Scope (\_SB) {
//   Device (PCI0) {
//     Name (_HID, 0x080AD041) // PNP0A08
//     Name (_BBN, 0)
//     Name (_PRT, Package (5) {
//       Package (4) { 0x0001FFFF, 0, 0, 0x10 },
//       Package (4) { 0x0001FFFF, 1, LNKA, 3 },
//       Package (4) { 0x00020000, 0, 0, 0x11 },
//       Package (4) { 0x00140001, 2, 0, 0x12 },
//       Package (4) { 0x0003FFFF, 3, "LNKB", 1 },
//     })
//   }
// }
const ROOT_BRIDGE_AML: &[u8] = &[
    0x10, 0x4F, 0x06, 0x5C, 0x5F, 0x53, 0x42, 0x5F, 0x5B, 0x82, 0x46, 0x06, 0x50, 0x43, 0x49, 0x30,
    0x08, 0x5F, 0x48, 0x49, 0x44, 0x0C, 0x41, 0xD0, 0x0A, 0x08, 0x08, 0x5F, 0x42, 0x42, 0x4E, 0x00,
    0x08, 0x5F, 0x50, 0x52, 0x54, 0x12, 0x4A, 0x04, 0x05, 0x12, 0x0B, 0x04, 0x0C, 0xFF, 0xFF, 0x01,
    0x00, 0x00, 0x00, 0x0A, 0x10, 0x12, 0x0F, 0x04, 0x0C, 0xFF, 0xFF, 0x01, 0x00, 0x0A, 0x01, 0x4C,
    0x4E, 0x4B, 0x41, 0x0A, 0x03, 0x12, 0x0B, 0x04, 0x0C, 0x00, 0x00, 0x02, 0x00, 0x00, 0x00, 0x0A,
    0x11, 0x12, 0x0C, 0x04, 0x0C, 0x01, 0x00, 0x14, 0x00, 0x0A, 0x02, 0x00, 0x0A, 0x12, 0x12, 0x11,
    0x04, 0x0C, 0xFF, 0xFF, 0x03, 0x00, 0x0A, 0x03, 0x0D, 0x4C, 0x4E, 0x4B, 0x42, 0x00, 0x0A, 0x01,
];

// Scope (\_SB) { Device (PCI1) { Name (_HID, "PNP0A03")
//   Name (_PRT, Package (1) { Package (4) { 0x0005FFFF, 0, 0, 20 } }) } }
const PNP0A03_AML: &[u8] = &[
    0x10, 0x2F, 0x5C, 0x5F, 0x53, 0x42, 0x5F, 0x5B, 0x82, 0x27, 0x50, 0x43, 0x49, 0x31, 0x08, 0x5F,
    0x48, 0x49, 0x44, 0x0D, 0x50, 0x4E, 0x50, 0x30, 0x41, 0x30, 0x33, 0x00, 0x08, 0x5F, 0x50, 0x52,
    0x54, 0x12, 0x0E, 0x01, 0x12, 0x0B, 0x04, 0x0C, 0xFF, 0xFF, 0x05, 0x00, 0x00, 0x00, 0x0A, 0x14,
];

// Name (_PRT, Package) with a zero-byte PkgLength: value 0 is shorter than
// the length field itself.
const BAD_PACKAGE_LENGTH_AML: &[u8] = &[0x08, b'_', b'P', b'R', b'T', 0x12, 0x00];

fn table_with(signature: &[u8; 4], aml: &[u8]) -> Vec<u8> {
    let length = u32::try_from(36 + aml.len()).expect("fixture fits u32");
    let mut table = vec![0u8; 36];
    table[..4].copy_from_slice(signature);
    table[4..8].copy_from_slice(&length.to_le_bytes());
    table.extend_from_slice(aml);
    let sum = table.iter().fold(0u8, |acc, &byte| acc.wrapping_add(byte));
    table[9] = 0u8.wrapping_sub(sum);
    table
}

#[test]
fn decodes_gsi_and_link_entries() {
    let table = PrtTable::from_aml(ROOT_BRIDGE_AML).expect("fixture parses");
    assert_eq!(table.root_bridges().len(), 1);
    let root = &table.root_bridges()[0];
    assert_eq!(root.path, "\\_SB.PCI0");
    assert_eq!(root.hid, RootBridgeHid::Pnp0a08);
    assert_eq!(root.bus, 0);

    let entries = root.entries();
    assert_eq!(entries.len(), 5);
    assert_eq!(entries[0].address, 0x0001_FFFF);
    assert_eq!(entries[0].device(), 1);
    assert_eq!(entries[0].function(), 0xFFFF);
    assert_eq!(entries[0].pin, Pin::IntA);
    assert_eq!(entries[0].route, Route::Gsi(0x10));
    assert_eq!(
        entries[1].route,
        Route::Link {
            name: "LNKA".into(),
            source_index: 3,
        }
    );
    assert_eq!(entries[1].pin, Pin::IntB);
    assert_eq!(entries[2].address, 0x0002_0000);
    assert_eq!(entries[2].device(), 2);
    assert_eq!(entries[2].function(), 0);
    assert_eq!(entries[2].route, Route::Gsi(0x11));
    assert_eq!(entries[3].address, 0x0014_0001);
    assert_eq!(entries[3].device(), 0x14);
    assert_eq!(entries[3].function(), 1);
    assert_eq!(entries[3].pin, Pin::IntC);
    assert_eq!(entries[3].route, Route::Gsi(0x12));
    assert_eq!(
        entries[4].route,
        Route::Link {
            name: "LNKB".into(),
            source_index: 1,
        }
    );
}

#[test]
fn resolves_queries_and_reports_no_match() {
    let table = PrtTable::from_aml(ROOT_BRIDGE_AML).expect("fixture parses");

    assert_eq!(table.resolve(0, 0, 1, 7, Pin::IntA), Ok(Route::Gsi(0x10)));
    assert_eq!(
        table.resolve(0, 0, 1, 0, Pin::IntB),
        Ok(Route::Link {
            name: "LNKA".into(),
            source_index: 3,
        })
    );
    assert_eq!(table.resolve(0, 0, 2, 0, Pin::IntA), Ok(Route::Gsi(0x11)));
    assert_eq!(
        table.resolve(0, 0, 0x14, 1, Pin::IntC),
        Ok(Route::Gsi(0x12))
    );

    assert_eq!(
        table.resolve(0, 0, 0x14, 0, Pin::IntC),
        Err(Error::NoRoute {
            bus: 0,
            device: 0x14,
            function: 0,
            pin: Pin::IntC,
        })
    );
    assert_eq!(
        table.resolve(0, 1, 1, 0, Pin::IntA),
        Err(Error::UnknownBus { segment: 0, bus: 1 })
    );
    assert!(table.resolve(0, 0, 1, 0, Pin::IntD).is_err());
}

#[test]
fn finds_pnp0a03_root_bridge_with_string_hid() {
    let table = PrtTable::from_aml(PNP0A03_AML).expect("fixture parses");
    let root = &table.root_bridges()[0];
    assert_eq!(root.path, "\\_SB.PCI1");
    assert_eq!(root.hid, RootBridgeHid::Pnp0a03);
    assert_eq!(root.bus, 0);
    assert_eq!(root.entries().len(), 1);
    assert_eq!(root.entries()[0].device(), 5);
    assert_eq!(root.entries()[0].pin, Pin::IntA);
    assert_eq!(root.segment, 0);
    assert_eq!(table.resolve(0, 0, 5, 3, Pin::IntA), Ok(Route::Gsi(20)));
}

#[test]
fn parses_dsdt_and_ssdt_table_headers() {
    let dsdt = table_with(b"DSDT", ROOT_BRIDGE_AML);
    let ssdt = table_with(b"SSDT", PNP0A03_AML);

    let table = PrtTable::from_table(&dsdt).expect("DSDT parses");
    assert_eq!(table.root_bridges().len(), 1);

    let merged = PrtTable::from_tables(&[&dsdt, &ssdt]).expect("tables parse");
    assert_eq!(merged.root_bridges().len(), 2);
    assert_eq!(
        merged.resolve(0, 0, 1, 0, Pin::IntA),
        Err(Error::AmbiguousBus { segment: 0, bus: 0 })
    );

    let mut extended = PrtTable::default();
    extended.extend_from_table(&dsdt).expect("DSDT parses");
    extended.extend_from_table(&ssdt).expect("SSDT parses");
    assert_eq!(extended.root_bridges().len(), 2);
}

#[test]
fn rejects_truncated_and_malformed_aml() {
    for cut in [4usize, 12, ROOT_BRIDGE_AML.len() - 1] {
        let truncated = &ROOT_BRIDGE_AML[..cut];
        assert!(
            matches!(
                PrtTable::from_aml(truncated),
                Err(Error::Truncated | Error::InvalidPackageLength)
            ),
            "cut at {cut} should fail"
        );
    }

    assert_eq!(
        PrtTable::from_aml(BAD_PACKAGE_LENGTH_AML),
        Err(Error::InvalidPackageLength)
    );
    assert_eq!(
        PrtTable::from_aml(&[0x5B, 0x82, 0xFF]),
        Err(Error::Truncated)
    );
    assert!(PrtTable::from_aml(&[0x5B, 0x82]).is_err());
    assert!(PrtTable::from_aml(&[0x08, b'_', b'H', b'I', b'D', 0x0C]).is_err());
}

#[test]
fn rejects_bad_table_headers_and_lengths() {
    assert!(matches!(
        PrtTable::from_table(&[0u8; 35]),
        Err(Error::Truncated)
    ));
    assert!(matches!(
        PrtTable::from_table(&table_with(b"RSDT", &[])),
        Err(Error::InvalidTable(_))
    ));
    let mut truncated = table_with(b"DSDT", ROOT_BRIDGE_AML);
    truncated.pop();
    assert_eq!(PrtTable::from_table(&truncated), Err(Error::Truncated));
    let mut bad_length = table_with(b"DSDT", ROOT_BRIDGE_AML);
    bad_length[4..8].copy_from_slice(&8u32.to_le_bytes());
    assert!(matches!(
        PrtTable::from_table(&bad_length),
        Err(Error::InvalidTable(_))
    ));
}

#[test]
fn root_bridge_hid_constants() {
    assert_eq!(
        RootBridgeHid::from_eisa_id(0x030A_D041),
        Some(RootBridgeHid::Pnp0a03)
    );
    assert_eq!(
        RootBridgeHid::from_eisa_id(0x080A_D041),
        Some(RootBridgeHid::Pnp0a08)
    );
    assert_eq!(RootBridgeHid::from_eisa_id(0), None);
    assert_eq!(
        RootBridgeHid::from_id_string("PNP0A03"),
        Some(RootBridgeHid::Pnp0a03)
    );
    assert_eq!(RootBridgeHid::Pnp0a08.eisa_id(), 0x080A_D041);
    assert_eq!(Pin::from_raw(3), Some(Pin::IntD));
    assert_eq!(Pin::IntB.raw(), 1);
}

fn seg(text: &str) -> Vec<u8> {
    let mut bytes = text.as_bytes().to_vec();
    assert!(bytes.len() <= 4, "segment too long: {text}");
    while bytes.len() < 4 {
        bytes.push(b'_');
    }
    bytes
}

fn name_tail(path: &str) -> Vec<u8> {
    let segments: Vec<&str> = path.split('.').filter(|part| !part.is_empty()).collect();
    let mut out = Vec::new();
    match segments.len() {
        0 => {}
        1 => {}
        2 => out.push(0x2E),
        n => {
            out.push(0x2F);
            out.push(n as u8);
        }
    }
    for segment in segments {
        out.extend(seg(segment));
    }
    out
}

fn relative_name(path: &str) -> Vec<u8> {
    name_tail(path)
}

fn absolute_name(path: &str) -> Vec<u8> {
    let mut out = vec![b'\\'];
    if path.is_empty() {
        out.push(0x00);
    } else {
        out.extend(name_tail(path));
    }
    out
}

fn parent_name(path: &str) -> Vec<u8> {
    let mut out = vec![b'^'];
    out.extend(name_tail(path));
    out
}

fn wrapped(opcode: &[u8], body: &[u8]) -> Vec<u8> {
    for extra in 0..=3usize {
        let total = body.len() + 1 + extra;
        let max = if extra == 0 {
            0x3F
        } else {
            (1usize << (4 + 8 * extra)) - 1
        };
        if total <= max {
            let mut out = opcode.to_vec();
            if extra == 0 {
                out.push(total as u8);
            } else {
                out.push(((extra as u8) << 6) | ((total & 0x0F) as u8));
                let mut value = total >> 4;
                for _ in 0..extra {
                    out.push((value & 0xFF) as u8);
                    value >>= 8;
                }
            }
            out.extend_from_slice(body);
            return out;
        }
    }
    panic!("fixture too large for PkgLength");
}

fn scope(name: Vec<u8>, body: Vec<u8>) -> Vec<u8> {
    let mut inner = name;
    inner.extend(body);
    wrapped(&[0x10], &inner)
}

fn device(name: Vec<u8>, body: Vec<u8>) -> Vec<u8> {
    let mut inner = name;
    inner.extend(body);
    wrapped(&[0x5B, 0x82], &inner)
}

fn name(name: Vec<u8>, value: Vec<u8>) -> Vec<u8> {
    let mut out = vec![0x08];
    out.extend(name);
    out.extend(value);
    out
}

fn method(name: Vec<u8>, body: Vec<u8>) -> Vec<u8> {
    let mut inner = name;
    inner.push(0x00);
    inner.extend(body);
    wrapped(&[0x14], &inner)
}

fn int(value: u64) -> Vec<u8> {
    if value == 0 {
        vec![0x00]
    } else if value == 1 {
        vec![0x01]
    } else if value <= 0xFF {
        vec![0x0A, value as u8]
    } else if value <= 0xFFFF {
        vec![0x0B, value as u8, (value >> 8) as u8]
    } else if value <= 0xFFFF_FFFF {
        let mut out = vec![0x0C];
        out.extend((value as u32).to_le_bytes());
        out
    } else {
        let mut out = vec![0x0E];
        out.extend(value.to_le_bytes());
        out
    }
}

fn package(count: u8, items: &[Vec<u8>]) -> Vec<u8> {
    let mut body = vec![count];
    for item in items {
        body.extend_from_slice(item);
    }
    wrapped(&[0x12], &body)
}

fn var_package(count: Vec<u8>, items: &[Vec<u8>]) -> Vec<u8> {
    let mut body = count;
    for item in items {
        body.extend_from_slice(item);
    }
    wrapped(&[0x13], &body)
}

fn gsi_entry(device: u16, function: u16, pin: u8, gsi: u32) -> Vec<u8> {
    let address = (u32::from(device) << 16) | u32::from(function);
    package(
        4,
        &[
            int(u64::from(address)),
            int(u64::from(pin)),
            int(0),
            int(u64::from(gsi)),
        ],
    )
}

fn root_body(entries: Vec<Vec<u8>>) -> Vec<u8> {
    let mut body = name(relative_name("_HID"), int(0x080A_D041));
    body.extend(name(
        relative_name("_PRT"),
        package(entries.len() as u8, &entries),
    ));
    body
}

#[test]
fn finding1_reopened_scope_and_qualified_prt_collect_by_path() {
    let mut aml = scope(
        absolute_name("_SB"),
        device(
            relative_name("PCI0"),
            name(relative_name("_HID"), int(0x080A_D041)),
        ),
    );
    aml.extend(scope(
        absolute_name("_SB.PCI0"),
        name(
            relative_name("_PRT"),
            package(1, &[gsi_entry(1, 0, 0, 0x10)]),
        ),
    ));
    let table = PrtTable::from_aml(&aml).expect("reopened scope parses");
    assert_eq!(table.root_bridges().len(), 1);
    let root = &table.root_bridges()[0];
    assert_eq!(root.path, "\\_SB.PCI0");
    assert_eq!(root.entries().len(), 1);
    assert_eq!(table.resolve(0, 0, 1, 0, Pin::IntA), Ok(Route::Gsi(0x10)));

    let mut device_body = name(relative_name("_HID"), int(0x080A_D041));
    device_body.extend(name(
        relative_name("_PRT"),
        package(1, &[gsi_entry(1, 0, 0, 0x11)]),
    ));
    device_body.extend(name(
        relative_name("BRG0._PRT"),
        package(1, &[gsi_entry(2, 0, 0, 0x22)]),
    ));
    let aml = scope(
        absolute_name("_SB"),
        device(relative_name("PCI0"), device_body),
    );
    let table = PrtTable::from_aml(&aml).expect("qualified name parses");
    assert_eq!(table.root_bridges().len(), 1);
    let root = &table.root_bridges()[0];
    assert_eq!(root.path, "\\_SB.PCI0");
    assert_eq!(root.entries().len(), 1);
    assert_eq!(table.resolve(0, 0, 1, 0, Pin::IntA), Ok(Route::Gsi(0x11)));
}

#[test]
fn finding2_unresolved_bbn_and_normalized_paths() {
    let mut body = root_body(vec![gsi_entry(1, 0, 0, 0x10)]);
    body.extend(name(relative_name("_BBN"), relative_name("BUSN")));
    let aml = scope(absolute_name("_SB"), device(relative_name("PCI0"), body));
    assert_eq!(PrtTable::from_aml(&aml), Err(Error::UnresolvedBbn));

    let aml = scope(
        absolute_name(""),
        device(
            relative_name("PCI0"),
            root_body(vec![gsi_entry(1, 0, 0, 0x10)]),
        ),
    );
    let table = PrtTable::from_aml(&aml).expect("root scope parses");
    assert_eq!(table.root_bridges().len(), 1);
    assert_eq!(table.root_bridges()[0].path, "\\PCI0");
    assert_eq!(table.resolve(0, 0, 1, 0, Pin::IntA), Ok(Route::Gsi(0x10)));

    let mut aml = device(
        relative_name("PCI0"),
        name(relative_name("_HID"), int(0x080A_D041)),
    );
    aml.extend(scope(
        absolute_name("_SB"),
        scope(
            parent_name("PCI0"),
            name(
                relative_name("_PRT"),
                package(1, &[gsi_entry(1, 0, 0, 0x12)]),
            ),
        ),
    ));
    let table = PrtTable::from_aml(&aml).expect("parent path parses");
    assert_eq!(table.root_bridges().len(), 1);
    assert_eq!(table.root_bridges()[0].path, "\\PCI0");
    assert_eq!(table.resolve(0, 0, 1, 0, Pin::IntA), Ok(Route::Gsi(0x12)));
}

#[test]
fn finding3_nonrouting_terms_empty_package_and_varpackage() {
    // Module-level Store (One, Local0) must be skipped.
    let mut aml = vec![0x70, 0x01, 0x60];
    aml.extend(name(relative_name("BLOB"), package(4, &[])));
    aml.extend(scope(
        absolute_name("_SB"),
        device(
            relative_name("PCI0"),
            root_body(vec![gsi_entry(1, 0, 0, 0x10)]),
        ),
    ));
    let table = PrtTable::from_aml(&aml).expect("module Store parses");
    assert_eq!(table.root_bridges().len(), 1);
    assert_eq!(table.resolve(0, 0, 1, 0, Pin::IntA), Ok(Route::Gsi(0x10)));

    // Package (4) {} preserves four uninitialized slots.
    let aml = scope(
        absolute_name("_SB"),
        device(relative_name("PCI0"), {
            let mut body = name(relative_name("_HID"), int(0x080A_D041));
            body.extend(name(relative_name("_PRT"), package(4, &[])));
            body
        }),
    );
    let table = PrtTable::from_aml(&aml).expect("empty package parses");
    assert_eq!(table.root_bridges().len(), 1);
    assert!(table.root_bridges()[0].entries().is_empty());

    // Constant VarPackage (0x13) decodes like Package.
    let aml = scope(
        absolute_name("_SB"),
        device(relative_name("PCI0"), {
            let mut body = name(relative_name("_HID"), int(0x080A_D041));
            body.extend(name(
                relative_name("_PRT"),
                var_package(int(1), &[gsi_entry(1, 0, 0, 0x13)]),
            ));
            body
        }),
    );
    let table = PrtTable::from_aml(&aml).expect("VarPackage parses");
    assert_eq!(table.root_bridges().len(), 1);
    assert_eq!(table.resolve(0, 0, 1, 0, Pin::IntA), Ok(Route::Gsi(0x13)));
}

#[test]
fn rejects_oversized_varpackage_counts() {
    for count in [u64::MAX, u64::from(u32::MAX), 0x1_0000] {
        let mut body = name(relative_name("_HID"), int(0x080A_D041));
        body.extend(name(
            relative_name("_PRT"),
            var_package(int(count), &[gsi_entry(1, 0, 0, 0x10)]),
        ));
        let aml = scope(absolute_name("_SB"), device(relative_name("PCI0"), body));
        assert_eq!(
            PrtTable::from_aml(&aml),
            Err(Error::MalformedAml("VarPackage count exceeds maximum")),
            "count {count} should be rejected"
        );
    }
}

#[test]
fn varpackage_omitted_initializers_parse() {
    let mut aml = name(relative_name("FOO"), var_package(int(4), &[int(1)]));
    aml.extend(scope(
        absolute_name("_SB"),
        device(
            relative_name("PCI0"),
            root_body(vec![gsi_entry(1, 0, 0, 0x10)]),
        ),
    ));
    let dsdt = table_with(b"DSDT", &aml);
    let table = PrtTable::from_table(&dsdt).expect("DSDT with omitted VarPackage initializers");
    assert_eq!(table.root_bridges().len(), 1);
    assert_eq!(table.resolve(0, 0, 1, 0, Pin::IntA), Ok(Route::Gsi(0x10)));
}

#[test]
fn method_seg_and_bbn_are_unresolved() {
    let mut seg_body = root_body(vec![gsi_entry(1, 0, 0, 0x10)]);
    seg_body.extend(method(relative_name("_SEG"), Vec::new()));
    let aml = scope(
        absolute_name("_SB"),
        device(relative_name("PCI0"), seg_body),
    );
    assert_eq!(PrtTable::from_aml(&aml), Err(Error::UnresolvedSeg));

    let mut bbn_body = root_body(vec![gsi_entry(1, 0, 0, 0x10)]);
    bbn_body.extend(method(relative_name("_BBN"), Vec::new()));
    let aml = scope(
        absolute_name("_SB"),
        device(relative_name("PCI0"), bbn_body),
    );
    assert_eq!(PrtTable::from_aml(&aml), Err(Error::UnresolvedBbn));
}

#[test]
fn relative_scope_resolves_against_namespace_ancestors() {
    let mut sb_body = device(
        relative_name("PCI0"),
        name(relative_name("_HID"), int(0x080A_D041)),
    );
    let nested = scope(
        relative_name("PCI0"),
        name(
            relative_name("_PRT"),
            package(1, &[gsi_entry(1, 0, 0, 0x10)]),
        ),
    );
    sb_body.extend(device(relative_name("DEV0"), nested));
    let aml = scope(absolute_name("_SB"), sb_body);
    let table = PrtTable::from_aml(&aml).expect("relative scope parses");
    assert_eq!(table.root_bridges().len(), 1);
    let root = &table.root_bridges()[0];
    assert_eq!(root.path, "\\_SB.PCI0");
    assert_eq!(root.hid, RootBridgeHid::Pnp0a08);
    assert_eq!(root.entries().len(), 1);
    assert_eq!(table.resolve(0, 0, 1, 0, Pin::IntA), Ok(Route::Gsi(0x10)));
}

#[test]
fn merges_dsdt_hid_with_ssdt_prt_scope() {
    let dsdt_aml = scope(
        absolute_name("_SB"),
        device(
            relative_name("PCI0"),
            name(relative_name("_HID"), int(0x080A_D041)),
        ),
    );
    let ssdt_aml = scope(
        absolute_name("_SB.PCI0"),
        name(
            relative_name("_PRT"),
            package(1, &[gsi_entry(1, 0, 0, 0x10)]),
        ),
    );
    let dsdt = table_with(b"DSDT", &dsdt_aml);
    let ssdt = table_with(b"SSDT", &ssdt_aml);

    assert_eq!(
        PrtTable::from_table(&dsdt)
            .expect("DSDT parses")
            .root_bridges()
            .len(),
        0
    );
    assert_eq!(
        PrtTable::from_table(&ssdt)
            .expect("SSDT parses")
            .root_bridges()
            .len(),
        0
    );

    for reversed in [false, true] {
        let table = if reversed {
            PrtTable::from_tables(&[&ssdt, &dsdt]).expect("split tables parse")
        } else {
            PrtTable::from_tables(&[&dsdt, &ssdt]).expect("split tables parse")
        };
        assert_eq!(table.root_bridges().len(), 1);
        let root = &table.root_bridges()[0];
        assert_eq!(root.path, "\\_SB.PCI0");
        assert_eq!(root.hid, RootBridgeHid::Pnp0a08);
        assert_eq!(root.entries().len(), 1);
        assert_eq!(table.resolve(0, 0, 1, 0, Pin::IntA), Ok(Route::Gsi(0x10)));
    }
}

#[test]
fn finding4_segments_ambiguity_and_deferred_prt_decoding() {
    let mut sb_body = device(
        relative_name("PCI0"),
        root_body(vec![gsi_entry(1, 0, 0, 0x10)]),
    );
    let mut seg1 = name(relative_name("_HID"), int(0x080A_D041));
    seg1.extend(name(relative_name("_SEG"), int(1)));
    seg1.extend(name(
        relative_name("_PRT"),
        package(1, &[gsi_entry(1, 0, 0, 0x20)]),
    ));
    sb_body.extend(device(relative_name("PCI1"), seg1));
    let aml = scope(absolute_name("_SB"), sb_body);
    let table = PrtTable::from_aml(&aml).expect("two segments parse");
    assert_eq!(table.root_bridges().len(), 2);
    assert_eq!(table.root_bridges()[0].segment, 0);
    assert_eq!(table.root_bridges()[1].segment, 1);
    assert_eq!(table.resolve(0, 0, 1, 0, Pin::IntA), Ok(Route::Gsi(0x10)));
    assert_eq!(table.resolve(1, 0, 1, 0, Pin::IntA), Ok(Route::Gsi(0x20)));

    // An unresolved _SEG is a typed error.
    let mut seg_body = root_body(vec![gsi_entry(1, 0, 0, 0x10)]);
    seg_body.extend(name(relative_name("_SEG"), relative_name("SGNO")));
    let aml = scope(
        absolute_name("_SB"),
        device(relative_name("PCI0"), seg_body),
    );
    assert_eq!(PrtTable::from_aml(&aml), Err(Error::UnresolvedSeg));

    // Two roots on the same segment and bus are ambiguous.
    let mut sb_body = device(
        relative_name("PCI0"),
        root_body(vec![gsi_entry(1, 0, 0, 0x10)]),
    );
    sb_body.extend(device(
        relative_name("PCI1"),
        root_body(vec![gsi_entry(1, 0, 0, 0x20)]),
    ));
    let aml = scope(absolute_name("_SB"), sb_body);
    let table = PrtTable::from_aml(&aml).expect("duplicate bus parses");
    assert_eq!(
        table.resolve(0, 0, 1, 0, Pin::IntA),
        Err(Error::AmbiguousBus { segment: 0, bus: 0 })
    );

    // _PRT before _HID still binds, while a non-root _PRT is not decoded.
    let mut body = name(
        relative_name("_PRT"),
        package(1, &[gsi_entry(1, 0, 0, 0x30)]),
    );
    body.extend(name(relative_name("_HID"), int(0x080A_D041)));
    let mut other = name(relative_name("_HID"), int(0x1234_5678));
    other.extend(name(relative_name("_PRT"), int(0)));
    let aml = scope(absolute_name("_SB"), {
        let mut sb = device(relative_name("PCI0"), body);
        sb.extend(device(relative_name("BRG0"), other));
        sb
    });
    let table = PrtTable::from_aml(&aml).expect("deferred decode parses");
    assert_eq!(table.root_bridges().len(), 1);
    assert_eq!(table.root_bridges()[0].path, "\\_SB.PCI0");
    assert_eq!(table.resolve(0, 0, 1, 0, Pin::IntA), Ok(Route::Gsi(0x30)));
}

#[test]
fn method_prt_bridge_is_skipped_without_blocking_static_bridges() {
    let method_body = {
        let mut body = name(relative_name("_HID"), int(0x080A_D041));
        body.extend(method(relative_name("_PRT"), Vec::new()));
        body
    };
    let static_body = {
        let mut body = name(relative_name("_HID"), int(0x080A_D041));
        body.extend(name(relative_name("_BBN"), int(1)));
        body.extend(name(
            relative_name("_PRT"),
            package(1, &[gsi_entry(2, 0, 0, 0x20)]),
        ));
        body
    };
    let mut sb_body = device(relative_name("PCI0"), method_body);
    sb_body.extend(device(relative_name("PCI1"), static_body));
    let aml = scope(absolute_name("_SB"), sb_body);

    let table = PrtTable::from_aml(&aml).expect("method bridge does not abort parse");
    assert_eq!(table.root_bridges().len(), 1);
    let root = &table.root_bridges()[0];
    assert_eq!(root.path, "\\_SB.PCI1");
    assert_eq!(root.entries().len(), 1);
    assert_eq!(table.resolve(0, 1, 2, 0, Pin::IntA), Ok(Route::Gsi(0x20)));
}

#[test]
fn nested_device_with_ancestor_name_keeps_both_prt_tables() {
    let inner_body = {
        let mut body = root_body(vec![gsi_entry(2, 0, 0, 0x20)]);
        body.extend(name(relative_name("_BBN"), int(1)));
        body
    };
    let outer_body = {
        let mut body = root_body(vec![gsi_entry(1, 0, 0, 0x10)]);
        body.extend(device(relative_name("PCI0"), inner_body));
        body
    };
    let aml = scope(
        absolute_name("_SB"),
        device(relative_name("PCI0"), outer_body),
    );

    let table = PrtTable::from_aml(&aml).expect("nested device parses");
    assert_eq!(table.root_bridges().len(), 2);
    let outer = &table.root_bridges()[0];
    let inner = &table.root_bridges()[1];
    assert_eq!(outer.path, "\\_SB.PCI0");
    assert_eq!(inner.path, "\\_SB.PCI0.PCI0");
    assert_eq!(outer.entries().len(), 1);
    assert_eq!(inner.entries().len(), 1);
    assert_eq!(table.resolve(0, 0, 1, 0, Pin::IntA), Ok(Route::Gsi(0x10)));
    assert_eq!(table.resolve(0, 1, 2, 0, Pin::IntA), Ok(Route::Gsi(0x20)));
}

#[test]
fn rejects_corrupted_table_checksum() {
    let dsdt = table_with(b"DSDT", ROOT_BRIDGE_AML);
    let mut corrupted = dsdt.clone();
    // Flip the first entry's GSI byte (0x10 -> 0x11): AML stays syntactically
    // valid, so only the ACPI SDT checksum catches the corruption.
    let gsi_offset = 36
        + ROOT_BRIDGE_AML
            .windows(2)
            .position(|pair| pair == [0x0A, 0x10])
            .expect("GSI 0x10 byte literal present")
        + 1;
    corrupted[gsi_offset] = 0x11;

    assert_eq!(
        PrtTable::from_table(&corrupted),
        Err(Error::InvalidTable("checksum mismatch"))
    );
    assert_eq!(
        PrtTable::from_tables(&[&corrupted]),
        Err(Error::InvalidTable("checksum mismatch"))
    );

    // Trailing bytes beyond the declared SDT length are outside the checksum.
    let mut padded = dsdt;
    padded.extend_from_slice(&[0xDE, 0xAD, 0xBE, 0xEF]);
    let table = PrtTable::from_table(&padded).expect("valid checksum ignores trailing bytes");
    assert_eq!(table.resolve(0, 0, 1, 0, Pin::IntA), Ok(Route::Gsi(0x10)));
}

#[test]
fn rejects_empty_prt_subpackages() {
    for empty_row in [package(0, &[]), package(4, &[])] {
        let mut body = name(relative_name("_HID"), int(0x080A_D041));
        body.extend(name(relative_name("_PRT"), package(1, &[empty_row])));
        let aml = scope(absolute_name("_SB"), device(relative_name("PCI0"), body));
        assert!(
            matches!(PrtTable::from_aml(&aml), Err(Error::MalformedPrt(_))),
            "explicit empty _PRT subpackage must be rejected"
        );
    }

    // Mixing a valid row with an explicit empty subpackage must also fail.
    let mut body = name(relative_name("_HID"), int(0x080A_D041));
    body.extend(name(
        relative_name("_PRT"),
        package(2, &[gsi_entry(1, 0, 0, 0x10), package(4, &[])]),
    ));
    let aml = scope(absolute_name("_SB"), device(relative_name("PCI0"), body));
    assert!(matches!(
        PrtTable::from_aml(&aml),
        Err(Error::MalformedPrt(_))
    ));
}

#[test]
fn skips_method_prt_bridge_even_with_method_bbn_or_seg() {
    for dynamic_attr in ["_BBN", "_SEG"] {
        let mut method_body = name(relative_name("_HID"), int(0x080A_D041));
        method_body.extend(method(relative_name(dynamic_attr), Vec::new()));
        method_body.extend(method(relative_name("_PRT"), Vec::new()));

        let mut static_body = name(relative_name("_HID"), int(0x080A_D041));
        static_body.extend(name(relative_name("_BBN"), int(1)));
        static_body.extend(name(
            relative_name("_PRT"),
            package(1, &[gsi_entry(2, 0, 0, 0x20)]),
        ));

        let mut sb_body = device(relative_name("PCI0"), method_body);
        sb_body.extend(device(relative_name("PCI1"), static_body));
        let aml = scope(absolute_name("_SB"), sb_body);

        let table = PrtTable::from_aml(&aml).expect("Method(_PRT) bridge should be skipped");
        assert_eq!(table.root_bridges().len(), 1);
        assert_eq!(table.root_bridges()[0].path, "\\_SB.PCI1");
        assert_eq!(table.resolve(0, 1, 2, 0, Pin::IntA), Ok(Route::Gsi(0x20)));
    }
}
