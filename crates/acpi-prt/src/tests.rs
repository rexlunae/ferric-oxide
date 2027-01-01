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

    assert_eq!(table.resolve(0, 1, 7, Pin::IntA), Ok(Route::Gsi(0x10)));
    assert_eq!(
        table.resolve(0, 1, 0, Pin::IntB),
        Ok(Route::Link {
            name: "LNKA".into(),
            source_index: 3,
        })
    );
    assert_eq!(table.resolve(0, 2, 0, Pin::IntA), Ok(Route::Gsi(0x11)));
    assert_eq!(table.resolve(0, 0x14, 1, Pin::IntC), Ok(Route::Gsi(0x12)));

    assert_eq!(
        table.resolve(0, 0x14, 0, Pin::IntC),
        Err(Error::NoRoute {
            bus: 0,
            device: 0x14,
            function: 0,
            pin: Pin::IntC,
        })
    );
    assert_eq!(table.resolve(1, 1, 0, Pin::IntA), Err(Error::UnknownBus(1)));
    assert!(table.resolve(0, 1, 0, Pin::IntD).is_err());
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
    assert_eq!(table.resolve(0, 5, 3, Pin::IntA), Ok(Route::Gsi(20)));
}

#[test]
fn parses_dsdt_and_ssdt_table_headers() {
    let dsdt = table_with(b"DSDT", ROOT_BRIDGE_AML);
    let ssdt = table_with(b"SSDT", PNP0A03_AML);

    let table = PrtTable::from_table(&dsdt).expect("DSDT parses");
    assert_eq!(table.root_bridges().len(), 1);

    let merged = PrtTable::from_tables(&[&dsdt, &ssdt]).expect("tables parse");
    assert_eq!(merged.root_bridges().len(), 2);
    assert_eq!(merged.resolve(0, 1, 0, Pin::IntA), Ok(Route::Gsi(0x10)));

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
