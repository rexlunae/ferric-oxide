//! xHCI extended capability records and their accessors.
//!
//! The Supported Protocol capability (xHCI 1.2, section 7.2.1) holds its name string in a
//! little-endian dword, so the wire bytes come out in reading order.

use std::ops::Range;
use std::ptr::NonNull;
use std::{fmt, mem, ptr, slice};

use common::io::{Io, Mmio};
use simple_endian::{Endianize, FromSlice, LittleEndian};

pub struct ExtendedCapabilitiesIter {
    base: *const u8,
}
impl ExtendedCapabilitiesIter {
    pub unsafe fn new(base: *const u8) -> Self {
        Self { base }
    }
}
impl Iterator for ExtendedCapabilitiesIter {
    type Item = (NonNull<u8>, u8); // pointer, capability id

    fn next(&mut self) -> Option<Self::Item> {
        unsafe {
            let current = NonNull::new(self.base as *mut _)?;

            let reg = current.cast::<Mmio<u32>>().as_ref().read();
            let capability_id = (reg & 0xFF) as u8;
            let next_rel_in_dwords = ((reg & 0xFF00) >> 8) as u8;

            let next_rel = u16::from(next_rel_in_dwords) << 2;

            self.base = if next_rel != 0 {
                self.base.offset(next_rel as isize)
            } else {
                ptr::null()
            };

            Some((current, capability_id))
        }
    }
}

#[repr(u8)]
pub enum CapabilityId {
    // bit 0 is reserved
    UsbLegacySupport = 1,
    SupportedProtocol,
    ExtendedPowerManagement,
    IoVirtualization,
    MessageInterrupt,
    LocalMem,
    // bits 7-9 are reserved
    UsbDebugCapability = 10,
    // bits 11-16 are reserved
    ExtendedMessageInterrupt = 17,
    // bits 18-191 are reserved
    // bits 192-255 are vendor-defined
}

#[repr(C, packed)]
pub struct SupportedProtoCap {
    a: Mmio<u32>,
    b: Mmio<u32>,
    c: Mmio<u32>,
    d: Mmio<u32>,
    protocol_speeds: [u8; 0],
}

#[repr(C, packed)]
pub struct ProtocolSpeed {
    a: Mmio<u32>,
}

pub const PROTO_SPEED_PSIV_MASK: u32 = 0x0000_000F;
pub const PROTO_SPEED_PSIV_SHIFT: u8 = 0;

pub const PROTO_SPEED_PSIE_MASK: u32 = 0x0000_0030;
pub const PROTO_SPEED_PSIE_SHIFT: u8 = 4;

pub const PROTO_SPEED_PLT_MASK: u32 = 0x0000_00C0;
pub const PROTO_SPEED_PLT_SHIFT: u8 = 6;

pub const PROTO_SPEED_PFD_BIT: u32 = 1 << PROTO_SPEED_PFD_SHIFT;
pub const PROTO_SPEED_PFD_SHIFT: u8 = 8;

pub const PROTO_SPEED_LP_MASK: u32 = 0x0000_C000;
pub const PROTO_SPEED_LP_SHIFT: u8 = 14;

pub const PROTO_SPEED_PSIM_MASK: u32 = 0xFFFF_0000;
pub const PROTO_SPEED_PSIM_SHIFT: u8 = 16;

#[repr(u8)]
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub enum Psie {
    Bps,
    Kbps,
    Mbps,
    Gbps,
}
#[repr(u8)]
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum Plt {
    Symmetric,
    Reserved,
    AsymmetricRx,
    AsymmetricTx,
}
#[repr(u8)]
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum Lp {
    SuperSpeed,
    SuperSpeedPlus,
    Rsvd2,
    Rsvd3,
}

impl ProtocolSpeed {
    pub const fn from_raw(raw: u32) -> Self {
        Self { a: Mmio::new(raw) }
    }
    pub fn is_lowspeed(&self) -> bool {
        self.psim() == 1500 && self.psie() == Psie::Kbps && !self.pfd()
    }
    pub fn is_fullspeed(&self) -> bool {
        self.psim() == 12 && self.psie() == Psie::Mbps && !self.pfd()
    }
    pub fn is_highspeed(&self) -> bool {
        self.psim() == 480 && self.psie() == Psie::Mbps && !self.pfd()
    }
    pub fn is_superspeed_gen1x1(&self) -> bool {
        self.psim() == 5 && self.psie() == Psie::Gbps && self.pfd() && self.lp() == Lp::SuperSpeed
    }
    pub fn is_superspeedplus_gen2x1(&self) -> bool {
        self.psim() == 10
            && self.psie() == Psie::Gbps
            && self.pfd()
            && self.lp() == Lp::SuperSpeedPlus
    }
    pub fn is_superspeedplus_gen1x2(&self) -> bool {
        self.psim() == 10
            && self.psie() == Psie::Gbps
            && self.pfd()
            && self.lp() == Lp::SuperSpeedPlus
    }
    pub fn is_superspeedplus_gen2x2(&self) -> bool {
        self.psim() == 20
            && self.psie() == Psie::Gbps
            && self.pfd()
            && self.lp() == Lp::SuperSpeedPlus
    }
    pub fn is_superspeed_gen_x(&self) -> bool {
        self.is_superspeed_gen1x1()
            || self.is_superspeedplus_gen2x1()
            || self.is_superspeedplus_gen1x2()
            || self.is_superspeedplus_gen2x2()
    }
    /// Protocol speed ID value
    pub fn psiv(&self) -> u8 {
        ((self.a.read() & PROTO_SPEED_PSIV_MASK) >> PROTO_SPEED_PSIV_SHIFT) as u8
    }
    pub fn psie_raw(&self) -> u8 {
        ((self.a.read() & PROTO_SPEED_PSIE_MASK) >> PROTO_SPEED_PSIE_SHIFT) as u8
    }
    /// Protocol speed ID exponent
    pub fn psie(&self) -> Psie {
        // safe because psie_raw can only return values in 0..=3
        unsafe { mem::transmute(self.psie_raw()) }
    }
    pub fn plt_raw(&self) -> u8 {
        ((self.a.read() & PROTO_SPEED_PLT_MASK) >> PROTO_SPEED_PLT_SHIFT) as u8
    }
    /// PSI type
    pub fn plt(&self) -> Plt {
        // safe because plt_raw can only return values in 0..=3
        unsafe { mem::transmute(self.plt_raw()) }
    }
    /// PSI Full-duplex
    pub fn pfd(&self) -> bool {
        self.a.readf(PROTO_SPEED_PFD_BIT)
    }
    pub fn lp_raw(&self) -> u8 {
        ((self.a.read() & PROTO_SPEED_LP_MASK) >> PROTO_SPEED_LP_SHIFT) as u8
    }
    /// Link protocol
    pub fn lp(&self) -> Lp {
        // safe because lp_raw can only return values in 0..=3
        unsafe { mem::transmute(self.lp_raw()) }
    }
    /// Protocol speed ID mantissa
    pub fn psim(&self) -> u16 {
        ((self.a.read() & PROTO_SPEED_PSIM_MASK) >> PROTO_SPEED_PSIM_SHIFT) as u16
    }
}

impl fmt::Debug for ProtocolSpeed {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.debug_struct("ProtocolSpeed")
            .field("psiv", &self.psiv())
            .field("psie", &self.psie())
            .field("plt", &self.plt())
            .field("pfd", &self.pfd())
            .field("lp", &self.lp())
            .field("psim", &self.psim())
            .finish()
    }
}

pub const SUPP_PROTO_CAP_REV_MIN_MASK: u32 = 0x00FF_0000;
pub const SUPP_PROTO_CAP_REV_MIN_SHIFT: u8 = 16;

pub const SUPP_PROTO_CAP_REV_MAJ_MASK: u32 = 0xFF00_0000;
pub const SUPP_PROTO_CAP_REV_MAJ_SHIFT: u8 = 24;

pub const SUPP_PROTO_CAP_COMPAT_PORT_OFF_MASK: u32 = 0x0000_00FF;
pub const SUPP_PROTO_CAP_COMPAT_PORT_OFF_SHIFT: u8 = 0;

pub const SUPP_PROTO_CAP_COMPAT_PORT_CNT_MASK: u32 = 0x0000_FF00;
pub const SUPP_PROTO_CAP_COMPAT_PORT_CNT_SHIFT: u8 = 8;

pub const SUPP_PROTO_CAP_PROTO_DEF_MASK: u32 = 0x0FFF_0000;
pub const SUPP_PROTO_CAP_PROTO_DEF_SHIFT: u8 = 16;

pub const SUPP_PROTO_CAP_PSIC_MASK: u32 = 0xF000_0000;
pub const SUPP_PROTO_CAP_PSIC_SHIFT: u8 = 28;

pub const SUPP_PROTO_CAP_PORT_SLOT_TYPE_MASK: u32 = 0x0000_001F;
pub const SUPP_PROTO_CAP_PORT_SLOT_TYPE_SHIFT: u8 = 0;

/// The little-endian Name String dword of a Supported Protocol capability (xHCI 1.2, 7.2.1).
///
/// The capability's four ASCII name octets are stored in little-endian byte order, so the
/// dword's wire bytes read as the string in order.
#[derive(Endianize, Clone, Copy, Debug, PartialEq, Eq)]
#[endian(le)]
#[repr(C)]
struct ProtocolNameString {
    name: u32,
}

const _: () = {
    assert!(mem::size_of::<ProtocolNameStringWire>() == 4);
    assert!(mem::offset_of!(ProtocolNameStringWire, name) == 0);
    assert!(mem::offset_of!(SupportedProtoCap, b) == 4);
};

impl ProtocolNameString {
    /// Decodes the name string from the capability's raw register value.
    fn from_register(value: u32) -> Self {
        Self::from(ProtocolNameStringWire {
            name: LittleEndian::from(value),
        })
    }

    /// The four octets in string order.
    fn octets(self) -> [u8; 4] {
        let wire = ProtocolNameStringWire::from(self);
        let mut out = [0; 4];
        let mut sink = SliceSink {
            bytes: &mut out,
            written: 0,
        };
        wire.name
            .write_to_extend(&mut sink)
            .expect("a u32 field writes its fixed width");
        assert_eq!(sink.written, mem::size_of::<u32>());
        out
    }

    /// Reads the name string from its four little-endian wire bytes.
    #[cfg(test)]
    fn read(bytes: &[u8; 4]) -> Self {
        Self::from(ProtocolNameStringWire {
            name: read_field(bytes, mem::offset_of!(ProtocolNameStringWire, name)),
        })
    }
}

/// Reads one endian-wrapped field from its offset in a fixed record.
#[cfg(test)]
fn read_field<T: FromSlice>(bytes: &[u8], offset: usize) -> T {
    T::read_from_slice(&bytes[offset..]).expect("a wire field fits its fixed-size record")
}

/// Collects a field's little-endian bytes into a fixed record.
struct SliceSink<'a> {
    bytes: &'a mut [u8],
    written: usize,
}

impl Extend<u8> for SliceSink<'_> {
    fn extend<T: IntoIterator<Item = u8>>(&mut self, iter: T) {
        for byte in iter {
            self.bytes[self.written] = byte;
            self.written += 1;
        }
    }
}

impl SupportedProtoCap {
    pub unsafe fn protocol_speeds(&self) -> &[ProtocolSpeed] {
        slice::from_raw_parts(
            &self.protocol_speeds as *const u8 as *const _,
            self.psic() as usize,
        )
    }
    pub unsafe fn protocol_speeds_mut(&mut self) -> &mut [ProtocolSpeed] {
        // XXX: Variance really is annoying sometimes.
        slice::from_raw_parts_mut(
            &self.protocol_speeds as *const u8 as *mut u8 as *mut _,
            self.psic() as usize,
        )
    }
    pub fn rev_minor(&self) -> u8 {
        ((self.a.read() & SUPP_PROTO_CAP_REV_MIN_MASK) >> SUPP_PROTO_CAP_REV_MIN_SHIFT) as u8
    }
    pub fn rev_major(&self) -> u8 {
        ((self.a.read() & SUPP_PROTO_CAP_REV_MAJ_MASK) >> SUPP_PROTO_CAP_REV_MAJ_SHIFT) as u8
    }
    pub fn name_string(&self) -> [u8; 4] {
        ProtocolNameString::from_register(self.b.read()).octets()
    }
    pub fn compat_port_offset(&self) -> u8 {
        ((self.c.read() & SUPP_PROTO_CAP_COMPAT_PORT_OFF_MASK)
            >> SUPP_PROTO_CAP_COMPAT_PORT_OFF_SHIFT) as u8
    }
    pub fn compat_port_count(&self) -> u8 {
        ((self.c.read() & SUPP_PROTO_CAP_COMPAT_PORT_CNT_MASK)
            >> SUPP_PROTO_CAP_COMPAT_PORT_CNT_SHIFT) as u8
    }
    pub fn compat_port_range(&self) -> Range<u8> {
        self.compat_port_offset()..self.compat_port_offset() + self.compat_port_count()
    }

    pub fn proto_defined(&self) -> u16 {
        ((self.c.read() & SUPP_PROTO_CAP_PROTO_DEF_MASK) >> SUPP_PROTO_CAP_PROTO_DEF_SHIFT) as u16
    }
    pub fn psic(&self) -> u8 {
        ((self.c.read() & SUPP_PROTO_CAP_PSIC_MASK) >> SUPP_PROTO_CAP_PSIC_SHIFT) as u8
    }
    pub fn proto_slot_ty(&self) -> u8 {
        ((self.d.read() & SUPP_PROTO_CAP_PORT_SLOT_TYPE_MASK)
            >> SUPP_PROTO_CAP_PORT_SLOT_TYPE_SHIFT) as u8
    }
}
impl fmt::Debug for SupportedProtoCap {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.debug_struct("SupportedProtoCap")
            .field("rev_minor", &self.rev_minor())
            .field("rev_major", &self.rev_major())
            .field("name_string", &String::from_utf8_lossy(&self.name_string()))
            .field("compat_port_offset", &self.compat_port_count())
            .field("compat_port_count", &self.compat_port_offset())
            .field("proto_defined", &self.proto_defined())
            .field("psic", &self.psic())
            .field("proto_slot_ty", &self.proto_slot_ty())
            .field("proto_speeds", unsafe {
                &self.protocol_speeds().to_owned()
            })
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn protocol_name_string_has_literal_little_endian_bytes() {
        assert_eq!(mem::size_of::<ProtocolNameStringWire>(), 4);
        assert_eq!(mem::offset_of!(ProtocolNameStringWire, name), 0);
        assert_eq!(mem::offset_of!(SupportedProtoCap, b), 4);

        // "xHCI" stored little-endian in the capability's Name String dword.
        let fixture = [0x78, 0x48, 0x43, 0x49];
        let record = ProtocolNameString::read(&fixture);
        assert_eq!(record, ProtocolNameString { name: 0x4943_4878 });
        assert_eq!(record.octets(), fixture);
        assert_eq!(
            ProtocolNameString::from_register(0x4943_4878).octets(),
            fixture
        );
    }
}
