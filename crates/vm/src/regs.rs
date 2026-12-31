//! vCPU register records for `GetRegs`/`SetRegs` and `GetSregs`/`SetSregs`.
//!
//! Both are fixed-size little-endian records. Segment attributes use one vendor-neutral
//! packed form, and [`Segment::vmx_access_rights`] and [`Segment::svm_attributes`] convert it
//! into the two backends' formats, so the conversion is written once and tested here.

use core::mem::{offset_of, size_of};

use simple_endian::Endianize;
use thiserror::Error;

use crate::wire::{field, put};

/// The general registers.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Regs {
    /// RAX, RBX, RCX, RDX, RSI, RDI, RBP, RSP, then R8–R15, in that order.
    pub gprs: [u64; 16],
    /// RIP.
    pub rip: u64,
    /// RFLAGS.
    pub rflags: u64,
}

/// The little-endian wire layout of [`Regs`]: sixteen general registers, RIP and RFLAGS.
#[derive(Endianize)]
#[endian(le)]
#[repr(C)]
struct RegsLayout {
    gprs: [u64; 16],
    rip: u64,
    rflags: u64,
}

const _: () = {
    assert!(size_of::<RegsLayoutWire>() == Regs::BYTES);
    assert!(offset_of!(RegsLayoutWire, gprs) == 0);
    assert!(offset_of!(RegsLayoutWire, rip) == 128);
    assert!(offset_of!(RegsLayoutWire, rflags) == 136);
};

impl RegsLayout {
    /// Reads the wire layout from its fixed-size bytes.
    fn read(bytes: &[u8]) -> Self {
        let wire = RegsLayoutWire {
            gprs: field(bytes, offset_of!(RegsLayoutWire, gprs)),
            rip: field(bytes, offset_of!(RegsLayoutWire, rip)),
            rflags: field(bytes, offset_of!(RegsLayoutWire, rflags)),
        };
        wire.into()
    }

    /// Writes the layout into its fixed-size bytes.
    fn bytes(self) -> [u8; Regs::BYTES] {
        let wire = RegsLayoutWire::from(self);
        let mut out = [0; Regs::BYTES];
        put(&wire.gprs, &mut out, offset_of!(RegsLayoutWire, gprs));
        put(&wire.rip, &mut out, offset_of!(RegsLayoutWire, rip));
        put(&wire.rflags, &mut out, offset_of!(RegsLayoutWire, rflags));
        out
    }
}

impl Regs {
    /// The record's size.
    pub const BYTES: usize = 18 * 8;

    /// The record.
    pub fn to_bytes(&self) -> [u8; Self::BYTES] {
        RegsLayout {
            gprs: self.gprs,
            rip: self.rip,
            rflags: self.rflags,
        }
        .bytes()
    }

    /// The registers a record holds.
    ///
    /// # Errors
    ///
    /// [`RegsError::Length`] when `bytes` is not [`Regs::BYTES`] long.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, RegsError> {
        if bytes.len() != Self::BYTES {
            return Err(RegsError::Length);
        }
        let layout = RegsLayout::read(bytes);
        Ok(Self {
            gprs: layout.gprs,
            rip: layout.rip,
            rflags: layout.rflags,
        })
    }
}

/// A segment register: base, limit, selector and packed attributes.
///
/// The attributes are: type in bits 3:0, S 4, DPL 6:5, P 7, AVL 8, L 9, D/B 10, G 11 and
/// *unusable* in bit 12 (a null segment loaded in 64-bit mode). Bits 15:13 are reserved.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Segment {
    /// The base.
    pub base: u64,
    /// The limit.
    pub limit: u32,
    /// The selector.
    pub selector: u16,
    /// The packed attributes.
    pub attributes: u16,
}

const SEGMENT_BYTES: usize = 16;
const TABLE_BYTES: usize = 16;

/// The little-endian wire layout of [`Segment`]: base, limit, selector and attributes.
#[derive(Endianize)]
#[endian(le)]
#[repr(C)]
struct SegmentLayout {
    base: u64,
    limit: u32,
    selector: u16,
    attributes: u16,
}

const _: () = {
    assert!(size_of::<SegmentLayoutWire>() == SEGMENT_BYTES);
    assert!(offset_of!(SegmentLayoutWire, base) == 0);
    assert!(offset_of!(SegmentLayoutWire, limit) == 8);
    assert!(offset_of!(SegmentLayoutWire, selector) == 12);
    assert!(offset_of!(SegmentLayoutWire, attributes) == 14);
};

const UNUSABLE: u16 = 1 << 12;

impl Segment {
    /// The access-rights value for a VMCS: type 3:0, S 4, DPL 6:5, P 7, AVL 12, L 13, D/B 14,
    /// G 15, unusable 16.
    pub const fn vmx_access_rights(self) -> u32 {
        let low = (self.attributes & 0xff) as u32;
        let high = ((self.attributes >> 8) & 0xf) as u32;
        let unusable = ((self.attributes & UNUSABLE) != 0) as u32;
        low | (high << 12) | (unusable << 16)
    }

    /// The attributes for a VMCB: the same packed form without the unusable bit, which SVM
    /// expresses by a clear P bit.
    pub const fn svm_attributes(self) -> u16 {
        if self.attributes & UNUSABLE != 0 {
            self.attributes & 0x0f7f
        } else {
            self.attributes & 0x0fff
        }
    }

    /// The segment from VMCS access rights, with the other fields given.
    pub const fn from_vmx(base: u64, limit: u32, selector: u16, access_rights: u32) -> Self {
        let low = (access_rights & 0xff) as u16;
        let high = ((access_rights >> 12) & 0xf) as u16;
        let unusable = if access_rights & (1 << 16) != 0 {
            UNUSABLE
        } else {
            0
        };
        Self {
            base,
            limit,
            selector,
            attributes: low | (high << 8) | unusable,
        }
    }
}

impl From<Segment> for SegmentLayout {
    fn from(segment: Segment) -> Self {
        Self {
            base: segment.base,
            limit: segment.limit,
            selector: segment.selector,
            attributes: segment.attributes,
        }
    }
}

impl From<SegmentLayout> for Segment {
    fn from(layout: SegmentLayout) -> Self {
        Self {
            base: layout.base,
            limit: layout.limit,
            selector: layout.selector,
            attributes: layout.attributes,
        }
    }
}

impl SegmentLayout {
    /// Reads the wire layout from its fixed-size bytes and rejects reserved attribute bits.
    fn read(bytes: &[u8]) -> Result<Self, RegsError> {
        let wire = SegmentLayoutWire {
            base: field(bytes, offset_of!(SegmentLayoutWire, base)),
            limit: field(bytes, offset_of!(SegmentLayoutWire, limit)),
            selector: field(bytes, offset_of!(SegmentLayoutWire, selector)),
            attributes: field(bytes, offset_of!(SegmentLayoutWire, attributes)),
        };
        let layout: Self = wire.into();
        if layout.attributes & 0xe000 != 0 {
            return Err(RegsError::Reserved);
        }
        Ok(layout)
    }

    /// The layout's fixed little-endian bytes.
    fn bytes(self) -> [u8; SEGMENT_BYTES] {
        let wire = SegmentLayoutWire::from(self);
        let mut out = [0; SEGMENT_BYTES];
        put(&wire.base, &mut out, offset_of!(SegmentLayoutWire, base));
        put(&wire.limit, &mut out, offset_of!(SegmentLayoutWire, limit));
        put(
            &wire.selector,
            &mut out,
            offset_of!(SegmentLayoutWire, selector),
        );
        put(
            &wire.attributes,
            &mut out,
            offset_of!(SegmentLayoutWire, attributes),
        );
        out
    }
}

/// A descriptor table register.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Table {
    /// The base.
    pub base: u64,
    /// The limit.
    pub limit: u16,
}

/// The little-endian wire layout of [`Table`]: base, limit and six reserved zero bytes.
#[derive(Endianize)]
#[endian(le)]
#[repr(C)]
struct TableLayout {
    base: u64,
    limit: u16,
    reserved: [u8; 6],
}

const _: () = {
    assert!(size_of::<TableLayoutWire>() == TABLE_BYTES);
    assert!(offset_of!(TableLayoutWire, base) == 0);
    assert!(offset_of!(TableLayoutWire, limit) == 8);
    assert!(offset_of!(TableLayoutWire, reserved) == 10);
};

impl From<Table> for TableLayout {
    fn from(table: Table) -> Self {
        Self {
            base: table.base,
            limit: table.limit,
            reserved: [0; 6],
        }
    }
}

impl From<TableLayout> for Table {
    fn from(layout: TableLayout) -> Self {
        Self {
            base: layout.base,
            limit: layout.limit,
        }
    }
}

impl TableLayout {
    /// Reads the wire layout from its fixed-size bytes and rejects non-zero padding.
    fn read(bytes: &[u8]) -> Result<Self, RegsError> {
        let wire = TableLayoutWire {
            base: field(bytes, offset_of!(TableLayoutWire, base)),
            limit: field(bytes, offset_of!(TableLayoutWire, limit)),
            reserved: field(bytes, offset_of!(TableLayoutWire, reserved)),
        };
        let layout: Self = wire.into();
        if layout.reserved != [0; 6] {
            return Err(RegsError::Reserved);
        }
        Ok(layout)
    }

    /// The layout's fixed little-endian bytes.
    fn bytes(self) -> [u8; TABLE_BYTES] {
        let wire = TableLayoutWire::from(self);
        let mut out = [0; TABLE_BYTES];
        put(&wire.base, &mut out, offset_of!(TableLayoutWire, base));
        put(&wire.limit, &mut out, offset_of!(TableLayoutWire, limit));
        put(
            &wire.reserved,
            &mut out,
            offset_of!(TableLayoutWire, reserved),
        );
        out
    }
}

/// The system registers.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Sregs {
    /// CS, DS, ES, FS, GS, SS, TR, LDTR, in that order.
    pub segments: [Segment; 8],
    /// GDTR.
    pub gdt: Table,
    /// IDTR.
    pub idt: Table,
    /// CR0.
    pub cr0: u64,
    /// CR2.
    pub cr2: u64,
    /// CR3.
    pub cr3: u64,
    /// CR4.
    pub cr4: u64,
    /// IA32_EFER.
    pub efer: u64,
    /// IA32_APIC_BASE.
    pub apic_base: u64,
}

/// The little-endian wire layout of [`Sregs`]: eight segments, GDTR, IDTR and six control
/// registers.
#[derive(Endianize)]
#[endian(le)]
#[repr(C)]
struct SregsLayout {
    segments: [u8; 8 * SEGMENT_BYTES],
    gdt: [u8; TABLE_BYTES],
    idt: [u8; TABLE_BYTES],
    cr0: u64,
    cr2: u64,
    cr3: u64,
    cr4: u64,
    efer: u64,
    apic_base: u64,
}

const _: () = {
    assert!(size_of::<SregsLayoutWire>() == Sregs::BYTES);
    assert!(offset_of!(SregsLayoutWire, segments) == 0);
    assert!(offset_of!(SregsLayoutWire, gdt) == 128);
    assert!(offset_of!(SregsLayoutWire, idt) == 144);
    assert!(offset_of!(SregsLayoutWire, cr0) == 160);
    assert!(offset_of!(SregsLayoutWire, cr2) == 168);
    assert!(offset_of!(SregsLayoutWire, cr3) == 176);
    assert!(offset_of!(SregsLayoutWire, cr4) == 184);
    assert!(offset_of!(SregsLayoutWire, efer) == 192);
    assert!(offset_of!(SregsLayoutWire, apic_base) == 200);
};

impl SregsLayout {
    /// Reads the wire layout from its fixed-size bytes.
    fn read(bytes: &[u8]) -> Self {
        let wire = SregsLayoutWire {
            segments: field(bytes, offset_of!(SregsLayoutWire, segments)),
            gdt: field(bytes, offset_of!(SregsLayoutWire, gdt)),
            idt: field(bytes, offset_of!(SregsLayoutWire, idt)),
            cr0: field(bytes, offset_of!(SregsLayoutWire, cr0)),
            cr2: field(bytes, offset_of!(SregsLayoutWire, cr2)),
            cr3: field(bytes, offset_of!(SregsLayoutWire, cr3)),
            cr4: field(bytes, offset_of!(SregsLayoutWire, cr4)),
            efer: field(bytes, offset_of!(SregsLayoutWire, efer)),
            apic_base: field(bytes, offset_of!(SregsLayoutWire, apic_base)),
        };
        wire.into()
    }

    /// Writes the layout into its fixed-size bytes.
    fn bytes(self) -> [u8; Sregs::BYTES] {
        let wire = SregsLayoutWire::from(self);
        let mut out = [0; Sregs::BYTES];
        put(
            &wire.segments,
            &mut out,
            offset_of!(SregsLayoutWire, segments),
        );
        put(&wire.gdt, &mut out, offset_of!(SregsLayoutWire, gdt));
        put(&wire.idt, &mut out, offset_of!(SregsLayoutWire, idt));
        put(&wire.cr0, &mut out, offset_of!(SregsLayoutWire, cr0));
        put(&wire.cr2, &mut out, offset_of!(SregsLayoutWire, cr2));
        put(&wire.cr3, &mut out, offset_of!(SregsLayoutWire, cr3));
        put(&wire.cr4, &mut out, offset_of!(SregsLayoutWire, cr4));
        put(&wire.efer, &mut out, offset_of!(SregsLayoutWire, efer));
        put(
            &wire.apic_base,
            &mut out,
            offset_of!(SregsLayoutWire, apic_base),
        );
        out
    }
}

impl Sregs {
    /// The record's size.
    pub const BYTES: usize = 8 * 16 + 2 * 16 + 6 * 8;

    /// The record.
    pub fn to_bytes(&self) -> [u8; Self::BYTES] {
        let mut segments = [0; 8 * SEGMENT_BYTES];
        for (chunk, segment) in segments.chunks_exact_mut(SEGMENT_BYTES).zip(&self.segments) {
            chunk.copy_from_slice(&SegmentLayout::from(*segment).bytes());
        }
        SregsLayout {
            segments,
            gdt: TableLayout::from(self.gdt).bytes(),
            idt: TableLayout::from(self.idt).bytes(),
            cr0: self.cr0,
            cr2: self.cr2,
            cr3: self.cr3,
            cr4: self.cr4,
            efer: self.efer,
            apic_base: self.apic_base,
        }
        .bytes()
    }

    /// The registers a record holds.
    ///
    /// # Errors
    ///
    /// [`RegsError::Length`] when `bytes` is not [`Sregs::BYTES`] long, and
    /// [`RegsError::Reserved`] when a reserved attribute or padding bit is set.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, RegsError> {
        if bytes.len() != Self::BYTES {
            return Err(RegsError::Length);
        }
        let layout = SregsLayout::read(bytes);
        let mut segments = [Segment::default(); 8];
        for (segment, chunk) in segments
            .iter_mut()
            .zip(layout.segments.chunks_exact(SEGMENT_BYTES))
        {
            *segment = SegmentLayout::read(chunk)?.into();
        }
        Ok(Self {
            segments,
            gdt: TableLayout::read(&layout.gdt)?.into(),
            idt: TableLayout::read(&layout.idt)?.into(),
            cr0: layout.cr0,
            cr2: layout.cr2,
            cr3: layout.cr3,
            cr4: layout.cr4,
            efer: layout.efer,
            apic_base: layout.apic_base,
        })
    }
}

/// Why bytes are not a register record.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Error)]
#[non_exhaustive]
pub enum RegsError {
    /// The record has the wrong length.
    #[error("a register record has the wrong length")]
    Length,
    /// A reserved bit is set.
    #[error("a register record sets a reserved bit")]
    Reserved,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn code64() -> Segment {
        // Type 0xb (execute/read, accessed), S, P, L.
        Segment {
            base: 0,
            limit: u32::MAX,
            selector: 0x08,
            attributes: 0x029b,
        }
    }

    #[test]
    fn regs_round_trip() {
        let regs = Regs {
            gprs: core::array::from_fn(|i| i as u64 * 0x1111),
            rip: 0xffff_ffff_8100_0000,
            rflags: 0x2,
        };
        assert_eq!(Regs::from_bytes(&regs.to_bytes()), Ok(regs));
        assert_eq!(Regs::from_bytes(&[0; 10]), Err(RegsError::Length));
    }

    #[test]
    fn sregs_round_trip_and_check_reserved_bits() {
        let mut sregs = Sregs {
            cr0: 0x8000_0011,
            cr3: 0x1000,
            cr4: 0x20,
            efer: 0x500,
            apic_base: 0xfee0_0900,
            gdt: Table {
                base: 0x5000,
                limit: 0x27,
            },
            ..Sregs::default()
        };
        sregs.segments[0] = code64();
        let bytes = sregs.to_bytes();
        assert_eq!(Sregs::from_bytes(&bytes), Ok(sregs));
        let mut bad = bytes;
        bad[15] = 0x80;
        assert_eq!(Sregs::from_bytes(&bad), Err(RegsError::Reserved));
        let mut bad = bytes;
        bad[128 + 12] = 1;
        assert_eq!(Sregs::from_bytes(&bad), Err(RegsError::Reserved));
        assert_eq!(Sregs::from_bytes(&bytes[1..]), Err(RegsError::Length));
    }

    #[test]
    fn attribute_conversions() {
        let cs = code64();
        assert_eq!(cs.vmx_access_rights(), 0x209b);
        assert_eq!(cs.svm_attributes(), 0x029b);
        assert_eq!(Segment::from_vmx(0, u32::MAX, 0x08, 0x209b), cs);
        let null = Segment {
            attributes: UNUSABLE | 0x0093,
            ..Segment::default()
        };
        assert_eq!(null.vmx_access_rights(), 0x1_0093);
        assert_eq!(null.svm_attributes() & 0x80, 0);
        assert_eq!(Segment::from_vmx(0, 0, 0, 0x1_0093), null);
    }

    #[test]
    fn regs_record_has_literal_little_endian_bytes() {
        let regs = Regs {
            gprs: core::array::from_fn(|i| ((i as u64 + 1) << 56) | 0x0007_0605_0403_0201),
            rip: 0x1817_1615_1413_1211,
            rflags: 0x2827_2625_2423_2221,
        };
        let fixture = [
            0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x01, // gprs[0]
            0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x02, // gprs[1]
            0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x03, // gprs[2]
            0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x04, // gprs[3]
            0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x05, // gprs[4]
            0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x06, // gprs[5]
            0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x07, // gprs[6]
            0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, // gprs[7]
            0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x09, // gprs[8]
            0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x0a, // gprs[9]
            0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x0b, // gprs[10]
            0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x0c, // gprs[11]
            0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x0d, // gprs[12]
            0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x0e, // gprs[13]
            0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x0f, // gprs[14]
            0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x10, // gprs[15]
            0x11, 0x12, 0x13, 0x14, 0x15, 0x16, 0x17, 0x18, // rip
            0x21, 0x22, 0x23, 0x24, 0x25, 0x26, 0x27, 0x28, // rflags
        ];
        assert_eq!(regs.to_bytes(), fixture);
        assert_eq!(Regs::from_bytes(&fixture), Ok(regs));
        assert_eq!(Regs::from_bytes(&fixture[..143]), Err(RegsError::Length));
        assert_eq!(Regs::from_bytes(&[0; 145]), Err(RegsError::Length));
    }

    #[test]
    fn segment_and_table_records_have_literal_little_endian_bytes() {
        let segment = Segment {
            base: 0x1122_3344_5566_7788,
            limit: 0x99aa_bbcc,
            selector: 0xddee,
            attributes: 0x029b,
        };
        let segment_fixture = [
            0x88, 0x77, 0x66, 0x55, 0x44, 0x33, 0x22, 0x11, // base
            0xcc, 0xbb, 0xaa, 0x99, // limit
            0xee, 0xdd, // selector
            0x9b, 0x02, // attributes
        ];
        assert_eq!(SegmentLayout::from(segment).bytes(), segment_fixture);
        let decoded: Segment = SegmentLayout::read(&segment_fixture)
            .expect("a valid segment record")
            .into();
        assert_eq!(decoded, segment);
        let mut bad = segment_fixture;
        bad[15] = 0x80;
        assert!(matches!(
            SegmentLayout::read(&bad),
            Err(RegsError::Reserved)
        ));

        let table = Table {
            base: 0x0102_0304_0506_0708,
            limit: 0x1122,
        };
        let table_fixture = [
            0x08, 0x07, 0x06, 0x05, 0x04, 0x03, 0x02, 0x01, // base
            0x22, 0x11, // limit
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // reserved
        ];
        assert_eq!(TableLayout::from(table).bytes(), table_fixture);
        let decoded: Table = TableLayout::read(&table_fixture)
            .expect("a valid table record")
            .into();
        assert_eq!(decoded, table);
        let mut bad = table_fixture;
        bad[10] = 1;
        assert!(matches!(TableLayout::read(&bad), Err(RegsError::Reserved)));
    }

    #[test]
    fn sregs_record_has_literal_little_endian_bytes() {
        let segment = Segment {
            base: 0x1122_3344_5566_7788,
            limit: 0x99aa_bbcc,
            selector: 0xddee,
            attributes: 0x029b,
        };
        let sregs = Sregs {
            segments: [segment; 8],
            gdt: Table {
                base: 0x0102_0304_0506_0708,
                limit: 0x1122,
            },
            idt: Table {
                base: 0x2122_2324_2526_2728,
                limit: 0x3132,
            },
            cr0: 0x4142_4344_4546_4748,
            cr2: 0x5152_5354_5556_5758,
            cr3: 0x6162_6364_6566_6768,
            cr4: 0x7172_7374_7576_7778,
            efer: 0x8182_8384_8586_8788,
            apic_base: 0x9192_9394_9596_9798,
        };
        let fixture = [
            0x88, 0x77, 0x66, 0x55, 0x44, 0x33, 0x22, 0x11, 0xcc, 0xbb, 0xaa, 0x99, 0xee, 0xdd,
            0x9b, 0x02, // CS
            0x88, 0x77, 0x66, 0x55, 0x44, 0x33, 0x22, 0x11, 0xcc, 0xbb, 0xaa, 0x99, 0xee, 0xdd,
            0x9b, 0x02, // DS
            0x88, 0x77, 0x66, 0x55, 0x44, 0x33, 0x22, 0x11, 0xcc, 0xbb, 0xaa, 0x99, 0xee, 0xdd,
            0x9b, 0x02, // ES
            0x88, 0x77, 0x66, 0x55, 0x44, 0x33, 0x22, 0x11, 0xcc, 0xbb, 0xaa, 0x99, 0xee, 0xdd,
            0x9b, 0x02, // FS
            0x88, 0x77, 0x66, 0x55, 0x44, 0x33, 0x22, 0x11, 0xcc, 0xbb, 0xaa, 0x99, 0xee, 0xdd,
            0x9b, 0x02, // GS
            0x88, 0x77, 0x66, 0x55, 0x44, 0x33, 0x22, 0x11, 0xcc, 0xbb, 0xaa, 0x99, 0xee, 0xdd,
            0x9b, 0x02, // SS
            0x88, 0x77, 0x66, 0x55, 0x44, 0x33, 0x22, 0x11, 0xcc, 0xbb, 0xaa, 0x99, 0xee, 0xdd,
            0x9b, 0x02, // TR
            0x88, 0x77, 0x66, 0x55, 0x44, 0x33, 0x22, 0x11, 0xcc, 0xbb, 0xaa, 0x99, 0xee, 0xdd,
            0x9b, 0x02, // LDTR
            0x08, 0x07, 0x06, 0x05, 0x04, 0x03, 0x02, 0x01, 0x22, 0x11, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x00, // gdt
            0x28, 0x27, 0x26, 0x25, 0x24, 0x23, 0x22, 0x21, 0x32, 0x31, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x00, // idt
            0x48, 0x47, 0x46, 0x45, 0x44, 0x43, 0x42, 0x41, // cr0
            0x58, 0x57, 0x56, 0x55, 0x54, 0x53, 0x52, 0x51, // cr2
            0x68, 0x67, 0x66, 0x65, 0x64, 0x63, 0x62, 0x61, // cr3
            0x78, 0x77, 0x76, 0x75, 0x74, 0x73, 0x72, 0x71, // cr4
            0x88, 0x87, 0x86, 0x85, 0x84, 0x83, 0x82, 0x81, // efer
            0x98, 0x97, 0x96, 0x95, 0x94, 0x93, 0x92, 0x91, // apic_base
        ];
        assert_eq!(sregs.to_bytes(), fixture);
        assert_eq!(Sregs::from_bytes(&fixture), Ok(sregs));
        assert_eq!(Sregs::from_bytes(&fixture[..207]), Err(RegsError::Length));
        assert_eq!(Sregs::from_bytes(&[0; 209]), Err(RegsError::Length));
        let mut bad = fixture;
        bad[15] = 0x80;
        assert_eq!(Sregs::from_bytes(&bad), Err(RegsError::Reserved));
        let mut bad = fixture;
        bad[128 + 10] = 1;
        assert_eq!(Sregs::from_bytes(&bad), Err(RegsError::Reserved));
    }
}
