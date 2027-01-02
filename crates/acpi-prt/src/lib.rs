//! ACPI `_PRT` PCI INTx routing tables (issue [#283]).
//!
//! On an ACPI-only boot, such as aarch64 under QEMU, the kernel has no device
//! tree `interrupt-map` for pcid to turn a PCI interrupt pin into an interrupt
//! controller input. Firmware instead describes the wiring in the DSDT or SSDT
//! of each PCI root bridge: the root bridge device has `_HID` `PNP0A03`
//! (PCI bus) or `PNP0A08` (PCI Express bus), its `_BBN` gives the secondary bus
//! number, its `_SEG` gives the PCI segment group, and its `_PRT` package maps
//! `(device, function, pin)` to either a GSI or an interrupt-link device.
//!
//! This crate is the host-testable slice of that path:
//!
//! - `PrtTable::from_aml` walks a raw DSDT/SSDT AML byte stream (and
//!   `PrtTable::from_table` accepts a full ACPI table with its 36-byte
//!   header), finding PCI root bridge devices and their `_PRT` packages.
//!   `PrtTable::from_tables` collects namespace entries from all tables before
//!   selecting roots, so `_HID` and `_PRT` may live in different tables. The
//!   walker only interprets the namespace structure needed to reach those
//!   devices; it does not evaluate arbitrary AML methods.
//! - `Entry` is a decoded `_PRT` entry: the raw `Address` DWord (whose high
//!   word is the PCI device and low word the function, like `_ADR`), the
//!   interrupt [`Pin`], and the route. `Route::Gsi` is a directly wired GSI;
//!   `Route::Link` names an interrupt-link device and its source index.
//! - `PrtTable::resolve` answers a `(segment, bus, device, function, pin)`
//!   query, matching the ACPI wildcard function (`0xFFFF`) and preferring an
//!   exact match. A query with no entry is [`Error::NoRoute`].
//! - [`Error`] is a typed error for malformed or truncated AML, bad `_PRT`
//!   entries, and unmatched routes. The parser never panics on table bytes.
//!
//! Wiring `PrtTable` into pcid so an ACPI-only aarch64 boot routes INTx
//! without the device-tree map is a follow-up; this crate deliberately stays
//! out of `userspace/base/drivers/pcid` and `crates/kernel`.
//!
//! The table layout follows the ACPI Specification, section 6.2.13 (`_PRT`),
//! section 6.1.1 (`_HID` EISA identifiers) and section 20.2 (AML encoding).
//! The `alloc` feature (enabled by default) provides the heap-backed table
//! API; without it the crate exposes the shared value types and errors.
//!
//! # Examples
//!
//! ```
//! # #[cfg(feature = "alloc")]
//! # fn main() {
//! use ferric_acpi_prt::{Pin, PrtTable, Route};
//!
//! // Scope (\_SB) {
//! //   Device (PCI0) {
//! //     Name (_HID, EisaId ("PNP0A08"))
//! //     Name (_PRT, Package (1) { Package (4) { 0x0001FFFF, 0, 0, 0x10 } })
//! //   }
//! // }
//! let aml: &[u8] = &[
//!     0x10, 0x2B, 0x5C, 0x5F, 0x53, 0x42, 0x5F, 0x5B, 0x82, 0x23, 0x50, 0x43, 0x49, 0x30, 0x08,
//!     0x5F, 0x48, 0x49, 0x44, 0x0C, 0x41, 0xD0, 0x0A, 0x08, 0x08, 0x5F, 0x50, 0x52, 0x54, 0x12,
//!     0x0E, 0x01, 0x12, 0x0B, 0x04, 0x0C, 0xFF, 0xFF, 0x01, 0x00, 0x00, 0x00, 0x0A, 0x10,
//! ];
//! let table = PrtTable::from_aml(aml).expect("valid AML");
//! assert_eq!(table.resolve(0, 0, 1, 0, Pin::IntA), Ok(Route::Gsi(0x10)));
//! # }
//! # #[cfg(not(feature = "alloc"))]
//! # fn main() {}
//! ```
//!
//! [#283]: https://github.com/rexlunae/ferric-oxide/issues/283

#![no_std]
#![forbid(unsafe_code)]
#![deny(missing_docs)]
#![deny(unsafe_op_in_unsafe_fn)]

#[cfg(feature = "alloc")]
extern crate alloc;
#[cfg(test)]
extern crate std;

#[cfg(feature = "alloc")]
mod aml;

#[cfg(feature = "alloc")]
use alloc::{string::String, vec::Vec};
use core::fmt;

/// EISA identifier for `PNP0A03`, a PCI host bridge.
pub const PNP0A03_EISA_ID: u32 = 0x030A_D041;
/// EISA identifier for `PNP0A08`, a PCI Express host bridge.
pub const PNP0A08_EISA_ID: u32 = 0x080A_D041;

/// A PCI interrupt pin, INTA through INTD.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum Pin {
    /// INTA.
    IntA = 0,
    /// INTB.
    IntB = 1,
    /// INTC.
    IntC = 2,
    /// INTD.
    IntD = 3,
}

impl Pin {
    /// Decode the `_PRT` Pin byte, or `None` when it is not 0 through 3.
    #[must_use]
    pub const fn from_raw(raw: u8) -> Option<Self> {
        match raw {
            0 => Some(Self::IntA),
            1 => Some(Self::IntB),
            2 => Some(Self::IntC),
            3 => Some(Self::IntD),
            _ => None,
        }
    }

    /// The `_PRT` Pin byte (`0` = INTA, `1` = INTB, `2` = INTC, `3` = INTD).
    #[must_use]
    pub const fn raw(self) -> u8 {
        self as u8
    }
}

/// The `_HID` of a PCI root bridge.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum RootBridgeHid {
    /// `PNP0A03`: a PCI bus.
    Pnp0a03,
    /// `PNP0A08`: a PCI Express bus.
    Pnp0a08,
}

impl RootBridgeHid {
    /// Match a DWord `_HID` EISA identifier.
    #[must_use]
    pub const fn from_eisa_id(id: u32) -> Option<Self> {
        match id {
            PNP0A03_EISA_ID => Some(Self::Pnp0a03),
            PNP0A08_EISA_ID => Some(Self::Pnp0a08),
            _ => None,
        }
    }

    /// Match the string form of `_HID` (`"PNP0A03"` or `"PNP0A08"`).
    #[must_use]
    pub fn from_id_string(id: &str) -> Option<Self> {
        match id {
            "PNP0A03" => Some(Self::Pnp0a03),
            "PNP0A08" => Some(Self::Pnp0a08),
            _ => None,
        }
    }

    /// The EISA identifier, as a little-endian DWord in the `_HID` package.
    #[must_use]
    pub const fn eisa_id(self) -> u32 {
        match self {
            Self::Pnp0a03 => PNP0A03_EISA_ID,
            Self::Pnp0a08 => PNP0A08_EISA_ID,
        }
    }
}

/// A resolved interrupt route for one `_PRT` entry.
#[cfg(feature = "alloc")]
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Route {
    /// The pin is wired directly to this GSI.
    Gsi(u32),
    /// The pin is wired through an interrupt-link device.
    Link {
        /// The interrupt-link device name from the `Source` field.
        name: String,
        /// The `SourceIndex` selecting an interrupt descriptor of the link.
        source_index: u32,
    },
}

/// One decoded entry of a PCI root bridge's `_PRT` package.
#[cfg(feature = "alloc")]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    /// The raw `_PRT` Address DWord.
    ///
    /// It uses the `_ADR` layout: the high word is the PCI device number and
    /// the low word is the function number, with `0xFFFF` in a word meaning
    /// any device or function.
    pub address: u32,
    /// The PCI interrupt pin (INTA through INTD).
    pub pin: Pin,
    /// The GSI or link device the pin is routed to.
    pub route: Route,
}

#[cfg(feature = "alloc")]
impl Entry {
    /// The PCI device number in the Address high word.
    #[must_use]
    pub const fn device(&self) -> u16 {
        (self.address >> 16) as u16
    }

    /// The PCI function number in the Address low word.
    #[must_use]
    pub const fn function(&self) -> u16 {
        self.address as u16
    }

    fn matches(&self, device: u8, function: u8, pin: Pin) -> bool {
        let device = u16::from(device);
        let function = u16::from(function);
        self.pin == pin
            && (self.device() == device || self.device() == 0xFFFF)
            && (self.function() == function || self.function() == 0xFFFF)
    }

    fn is_exact(&self, device: u8, function: u8) -> bool {
        self.device() == u16::from(device) && self.function() == u16::from(function)
    }
}

/// A PCI root bridge found in AML, with its decoded `_PRT` entries.
#[cfg(feature = "alloc")]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RootBridge {
    /// The device's AML path, for example `\_SB.PCI0`.
    pub path: String,
    /// The root bridge `_HID` that matched.
    pub hid: RootBridgeHid,
    /// The PCI segment group from `_SEG`, defaulting to 0 when absent.
    pub segment: u16,
    /// The secondary bus number from `_BBN`, defaulting to 0 when absent.
    pub bus: u8,
    entries: Vec<Entry>,
}

#[cfg(feature = "alloc")]
impl RootBridge {
    /// The decoded `_PRT` entries, in table order.
    #[must_use]
    pub fn entries(&self) -> &[Entry] {
        &self.entries
    }

    /// Find the entry for a device, function and pin on this bridge.
    ///
    /// An exact device/function match wins over an entry that uses a wildcard
    /// function or device (`0xFFFF`).
    #[must_use]
    pub fn find(&self, device: u8, function: u8, pin: Pin) -> Option<&Entry> {
        let mut wildcard = None;
        for entry in &self.entries {
            if !entry.matches(device, function, pin) {
                continue;
            }
            if entry.is_exact(device, function) {
                return Some(entry);
            }
            if wildcard.is_none() {
                wildcard = Some(entry);
            }
        }
        wildcard
    }
}

/// The PCI root bridges and `_PRT` entries parsed from ACPI tables.
#[cfg(feature = "alloc")]
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PrtTable {
    roots: Vec<RootBridge>,
}

#[cfg(feature = "alloc")]
impl PrtTable {
    /// Parse a raw DSDT/SSDT AML byte stream (the term list after the table
    /// header).
    ///
    /// # Errors
    ///
    /// Returns [`Error::Truncated`] when the stream ends inside a package,
    /// name or device, [`Error::InvalidPackageLength`] for an impossible
    /// package length, and other [`Error`] variants for malformed AML or
    /// `_PRT` entries.
    pub fn from_aml(aml: &[u8]) -> Result<Self, Error> {
        Ok(Self {
            roots: aml::find_root_bridges(aml)?,
        })
    }

    /// Parse a complete DSDT or SSDT table, including its 36-byte header.
    ///
    /// # Errors
    ///
    /// Returns [`Error::InvalidTable`] when the header is not a DSDT or SSDT,
    /// its length field is invalid, or its ACPI byte checksum does not sum to
    /// zero, [`Error::Truncated`] when the slice is shorter than the header's
    /// length, and the AML errors of [`PrtTable::from_aml`] for the table body.
    pub fn from_table(table: &[u8]) -> Result<Self, Error> {
        let body = table_body(table)?;
        Self::from_aml(body)
    }

    /// Parse several complete DSDT/SSDT tables and find root bridges in their
    /// merged namespace.
    ///
    /// Namespace entries are collected from every table before roots are
    /// selected, so a `Device` with `_HID` in the DSDT and its `Scope(...)`
    /// `_PRT` in an SSDT resolve as one root bridge.
    ///
    /// # Errors
    ///
    /// Returns the first table or AML error in the slice.
    pub fn from_tables(tables: &[&[u8]]) -> Result<Self, Error> {
        let mut namespace = aml::Namespace::default();
        for table in tables {
            let body = table_body(table)?;
            aml::collect_namespace(body, &mut namespace)?;
        }
        Ok(Self {
            roots: aml::roots_from_namespace(&namespace)?,
        })
    }

    /// Parse one complete DSDT/SSDT table and add its root bridges to this
    /// table.
    ///
    /// # Errors
    ///
    /// Returns the same errors as [`PrtTable::from_table`].
    pub fn extend_from_table(&mut self, table: &[u8]) -> Result<(), Error> {
        let parsed = Self::from_table(table)?;
        self.roots.extend(parsed.roots);
        Ok(())
    }

    /// The PCI root bridges found in the parsed tables.
    #[must_use]
    pub fn root_bridges(&self) -> &[RootBridge] {
        &self.roots
    }

    /// Resolve a `(segment, bus, device, function, pin)` query on the unique
    /// root bridge whose `_SEG` and `_BBN` (or default segment 0 and bus 0)
    /// match.
    ///
    /// # Errors
    ///
    /// Returns [`Error::UnknownBus`] when no parsed root bridge has that
    /// segment and bus, [`Error::AmbiguousBus`] when more than one does, and
    /// [`Error::NoRoute`] when the bridge has no matching `_PRT` entry.
    pub fn resolve(
        &self,
        segment: u16,
        bus: u8,
        device: u8,
        function: u8,
        pin: Pin,
    ) -> Result<Route, Error> {
        let mut matched = None;
        for root in &self.roots {
            if root.segment != segment || root.bus != bus {
                continue;
            }
            if matched.is_some() {
                return Err(Error::AmbiguousBus { segment, bus });
            }
            matched = Some(root);
        }
        let root = matched.ok_or(Error::UnknownBus { segment, bus })?;
        let entry = root.find(device, function, pin).ok_or(Error::NoRoute {
            bus,
            device,
            function,
            pin,
        })?;
        Ok(entry.route.clone())
    }
}

#[cfg(feature = "alloc")]
fn table_body(table: &[u8]) -> Result<&[u8], Error> {
    if table.len() < 36 {
        return Err(Error::Truncated);
    }
    let signature = table.get(0..4).ok_or(Error::Truncated)?;
    if signature != b"DSDT" && signature != b"SSDT" {
        return Err(Error::InvalidTable("signature is not DSDT or SSDT"));
    }
    let length_bytes: [u8; 4] = table
        .get(4..8)
        .and_then(|bytes| bytes.try_into().ok())
        .ok_or(Error::Truncated)?;
    let length = u32::from_le_bytes(length_bytes) as usize;
    if length < 36 {
        return Err(Error::InvalidTable("length is smaller than the header"));
    }
    if length > table.len() {
        return Err(Error::Truncated);
    }
    let table_bytes = table.get(..length).ok_or(Error::Truncated)?;
    let checksum = table_bytes
        .iter()
        .fold(0u8, |acc, &byte| acc.wrapping_add(byte));
    if checksum != 0 {
        return Err(Error::InvalidTable("checksum mismatch"));
    }
    table_bytes.get(36..).ok_or(Error::Truncated)
}

/// Errors from parsing ACPI AML or resolving a `_PRT` route.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Error {
    /// The AML stream ended before the expected object was complete.
    Truncated,
    /// A PkgLength field is shorter than its own encoding or extends beyond
    /// its container.
    InvalidPackageLength,
    /// A NameString has an invalid prefix, segment count or character.
    InvalidName,
    /// The AML is structurally malformed or uses an unsupported construct.
    MalformedAml(&'static str),
    /// A `_PRT` package entry does not have the required four-element shape.
    MalformedPrt(&'static str),
    /// A pin number is not in the range 0 through 3.
    InvalidPin(u32),
    /// A `_PRT` entry's source is neither GSI zero nor a link-device name.
    InvalidSource,
    /// An ACPI table header is invalid for the requested operation.
    InvalidTable(&'static str),
    /// A root bridge's `_BBN` is present but not a constant bus number.
    UnresolvedBbn,
    /// A root bridge's `_SEG` is present but not a constant segment number.
    UnresolvedSeg,
    /// No root bridge has the queried PCI segment and secondary bus number.
    UnknownBus {
        /// PCI segment group from `_SEG`.
        segment: u16,
        /// Secondary bus number from `_BBN`.
        bus: u8,
    },
    /// More than one root bridge has the queried PCI segment and secondary bus.
    AmbiguousBus {
        /// PCI segment group from `_SEG`.
        segment: u16,
        /// Secondary bus number from `_BBN`.
        bus: u8,
    },
    /// The root bridge has no `_PRT` entry for the query.
    NoRoute {
        /// Secondary bus number of the root bridge.
        bus: u8,
        /// PCI device number.
        device: u8,
        /// PCI function number.
        function: u8,
        /// PCI interrupt pin.
        pin: Pin,
    },
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Truncated => f.write_str("AML is truncated"),
            Self::InvalidPackageLength => f.write_str("invalid AML package length"),
            Self::InvalidName => f.write_str("invalid AML name"),
            Self::MalformedAml(reason) => write!(f, "malformed AML: {reason}"),
            Self::MalformedPrt(reason) => write!(f, "malformed _PRT entry: {reason}"),
            Self::InvalidPin(pin) => write!(f, "invalid PCI interrupt pin {pin}"),
            Self::InvalidSource => f.write_str("invalid _PRT interrupt source"),
            Self::InvalidTable(reason) => write!(f, "invalid ACPI table: {reason}"),
            Self::UnresolvedBbn => f.write_str("_BBN is not a constant bus number"),
            Self::UnresolvedSeg => f.write_str("_SEG is not a constant segment number"),
            Self::UnknownBus { segment, bus } => {
                write!(f, "no PCI root bridge for segment {segment} bus {bus}")
            }
            Self::AmbiguousBus { segment, bus } => {
                write!(
                    f,
                    "multiple PCI root bridges for segment {segment} bus {bus}"
                )
            }
            Self::NoRoute {
                bus,
                device,
                function,
                pin,
            } => write!(
                f,
                "no _PRT route for bus {bus} device {device} function {function} pin {}",
                pin.raw()
            ),
        }
    }
}

impl core::error::Error for Error {}

#[cfg(all(test, feature = "alloc"))]
mod tests;
