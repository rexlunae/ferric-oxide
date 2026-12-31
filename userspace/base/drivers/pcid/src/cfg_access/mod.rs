use std::sync::Mutex;
use std::{fs, io};

use common::io::{Io, MmioPtr};
use common::{MemoryType, PhysBorrowed, Prot};
use fdt::Fdt;
use pci_types::{ConfigRegionAccess, PciAddress};
use simple_endian::{BigEndian, Endianize};

use self::fallback::Pci;

mod fallback;

/// Decodes a big-endian 32-bit cell from a device-tree property.
fn be_u32(bytes: &[u8]) -> u32 {
    let raw = u32::from_ne_bytes(
        bytes
            .try_into()
            .expect("device-tree cell must be four bytes"),
    );
    BigEndian::<u32>::from_bits(raw).to_native()
}

pub struct InterruptMap {
    pub addr: [u32; 3],
    pub interrupt: u32,
    pub parent_phandle: u32,
    pub parent_interrupt: [u32; 3],
    pub parent_interrupt_cells: usize,
}

// address-cells == 3, size-cells == 2, interrupt-cells == 1
fn parse_interrupt_map(
    dt: &Fdt<'_>,
    node: fdt::node::FdtNode<'_, '_>,
) -> io::Result<(Vec<InterruptMap>, [u32; 4])> {
    let interrupt_map_property = node.property("interrupt-map").ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::NotFound,
            "pci-host-ecam-generic node has no interrupt-map property",
        )
    })?;
    let mut interrupt_map_data = interrupt_map_property.value.chunks_exact(4).map(be_u32);
    let mut interrupt_map = Vec::<InterruptMap>::new();
    while let Ok([addr1, addr2, addr3, int1, phandle]) = interrupt_map_data.next_chunk::<5>() {
        let parent = dt.find_phandle(phandle).unwrap();
        let parent_address_cells = be_u32(&parent.property("#address-cells").unwrap().value[..4]);
        match parent_address_cells {
            0 => {}
            1 => {
                assert_eq!(interrupt_map_data.next().unwrap(), 0);
            }
            2 => {
                assert_eq!(interrupt_map_data.next_chunk::<2>().unwrap(), [0, 0]);
            }
            3 => {
                assert_eq!(interrupt_map_data.next_chunk::<3>().unwrap(), [0, 0, 0]);
            }
            _ => break,
        };
        let parent_interrupt_cells = parent.interrupt_cells().unwrap();
        let parent_interrupt = match parent_interrupt_cells {
            1 if let Some(a) = interrupt_map_data.next() => [a, 0, 0],
            2 if let Ok([a, b]) = interrupt_map_data.next_chunk::<2>() => [a, b, 0],
            3 if let Ok([a, b, c]) = interrupt_map_data.next_chunk::<3>() => [a, b, c],
            _ => break,
        };
        interrupt_map.push(InterruptMap {
            addr: [addr1, addr2, addr3],
            interrupt: int1,
            parent_phandle: phandle,
            parent_interrupt,
            parent_interrupt_cells,
        });
    }

    let interrupt_map_mask = if let Some(interrupt_mask_node) = node.property("interrupt-map-mask")
    {
        let mut cells = interrupt_mask_node.value.chunks_exact(4).map(be_u32);
        cells.next_chunk::<4>().unwrap().to_owned()
    } else {
        [u32::MAX, u32::MAX, u32::MAX, u32::MAX]
    };
    Ok((interrupt_map, interrupt_map_mask))
}

/// Reads the PCI host bridge's interrupt-map and mask from `/scheme/kernel.dtb`.
fn dt_interrupt_routing() -> io::Result<(Vec<InterruptMap>, [u32; 4])> {
    let dtb = fs::read("/scheme/kernel.dtb")?;
    let dt = Fdt::new(&dtb).map_err(|err| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("invalid device tree: {err:?}"),
        )
    })?;
    let node = dt
        .find_compatible(&["pci-host-ecam-generic"])
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                "couldn't find pci-host-ecam-generic node in device tree",
            )
        })?;
    parse_interrupt_map(&dt, node)
}

// https://elinux.org/Device_Tree_Usage has a lot of useful information
fn locate_ecam_dtb<T>(
    f: impl FnOnce(PcieAllocs<'_>, Vec<InterruptMap>, [u32; 4]) -> io::Result<T>,
) -> io::Result<T> {
    let dtb = fs::read("/scheme/kernel.dtb")?;
    let dt = Fdt::new(&dtb).map_err(|err| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("invalid device tree: {err:?}"),
        )
    })?;

    let node = dt
        .find_compatible(&["pci-host-ecam-generic"])
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                "couldn't find pci-host-ecam-generic node in device tree",
            )
        })?;

    let address = node.reg().unwrap().next().unwrap().starting_address as u64;

    let bus_range = node.property("bus-range").unwrap();
    assert_eq!(bus_range.value.len(), 8);
    let start_bus = be_u32(&bus_range.value[0..4]);
    let end_bus = be_u32(&bus_range.value[4..8]);

    let (interrupt_map, interrupt_map_mask) = parse_interrupt_map(&dt, node)?;

    let allocs = [PcieAllocWire::from(PcieAlloc {
        base_addr: address,
        seg_group_num: 0,
        start_bus: start_bus.try_into().unwrap(),
        end_bus: end_bus.try_into().unwrap(),
        _rsvd: [0; 4],
    })];
    f(PcieAllocs(&allocs), interrupt_map, interrupt_map_mask)
}

pub const MCFG_NAME: [u8; 4] = *b"MCFG";

#[derive(Clone, Copy, Debug, Endianize)]
#[endian(le)]
#[wire_repr(C, packed)]
#[wire_derive(Clone, Copy, Debug)]
#[repr(C, packed)]
pub struct Mcfg {
    // base sdt fields
    name: [u8; 4],
    length: u32,
    revision: u8,
    checksum: u8,
    oem_id: [u8; 6],
    oem_table_id: [u8; 8],
    oem_revision: u32,
    creator_id: [u8; 4],
    creator_revision: u32,
    _rsvd: [u8; 8],
}
unsafe impl plain::Plain for McfgWire {}

/// The "Memory Mapped Enhanced Configuration Space Base Address Allocation Structure" (yes, it's
/// called that).
#[derive(Clone, Copy, Debug, Endianize)]
#[endian(le)]
#[wire_repr(C, packed)]
#[wire_derive(Clone, Copy, Debug)]
#[repr(C, packed)]
pub struct PcieAlloc {
    pub base_addr: u64,
    pub seg_group_num: u16,
    pub start_bus: u8,
    pub end_bus: u8,
    _rsvd: [u8; 4],
}
unsafe impl plain::Plain for PcieAllocWire {}

#[derive(Debug)]
struct PcieAllocs<'a>(&'a [PcieAllocWire]);

impl Mcfg {
    fn with<T>(
        f: impl FnOnce(PcieAllocs<'_>, Vec<InterruptMap>, [u32; 4]) -> io::Result<T>,
    ) -> io::Result<T> {
        let table_dir = fs::read_dir("/scheme/acpi/tables")?;

        // TODO: validate/print MCFG?

        for table_direntry in table_dir {
            let table_path = table_direntry?.path();

            // Every directory entry has to have a filename unless
            // the filesystem (or in this case acpid) misbehaves.
            // If it misbehaves we have worse problems than pcid
            // crashing. `as_encoded_bytes()` returns some superset
            // of ASCII, so directly comparing it with an ASCII name
            // is fine.
            let table_filename = table_path.file_name().unwrap().as_encoded_bytes();
            if table_filename.get(0..4) == Some(&MCFG_NAME) {
                let bytes = fs::read(table_path)?.into_boxed_slice();
                match Mcfg::parse(&*bytes) {
                    Some((_mcfg, allocs)) => {
                        log::debug!("MCFG ALLOCS {:?}", allocs.0);
                        // Ferric Oxide: read the aarch64 INTx interrupt-map from the device
                        // tree the bootloader supplied, even when ECAM comes from ACPI MCFG.
                        // An ACPI-only boot supplies no DTB (issue #283).
                        let (interrupt_map, interrupt_map_mask) = match dt_interrupt_routing() {
                            Ok(routing) => {
                                #[cfg(not(any(target_arch = "x86", target_arch = "x86_64")))]
                                if routing.0.is_empty() {
                                    // Issue #283: ACPI _PRT routing is not implemented, so an
                                    // ACPI-only aarch64 boot cannot route PCI INTx.
                                    log::warn!(
                                        "pcid: device-tree PCI interrupt map is empty; INTx routing is unavailable on ACPI-only boots (issue #283)"
                                    );
                                }
                                routing
                            }
                            Err(err) => {
                                #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
                                if err.kind() == io::ErrorKind::NotFound {
                                    log::debug!(
                                        "pcid: no device-tree PCI interrupt routing: {err}"
                                    );
                                } else {
                                    log::warn!(
                                        "pcid: could not read PCI interrupt routing from the device tree: {err}"
                                    );
                                }
                                #[cfg(not(any(target_arch = "x86", target_arch = "x86_64")))]
                                log::warn!(
                                    "pcid: no device-tree PCI interrupt map ({err}); INTx routing is unavailable on ACPI-only boots (issue #283)"
                                );
                                // Issue #283: ACPI-only boots have no DT interrupt map and ACPI
                                // _PRT routing is not implemented.
                                (Vec::new(), [u32::MAX, u32::MAX, u32::MAX, u32::MAX])
                            }
                        };
                        return f(allocs, interrupt_map, interrupt_map_mask);
                    }
                    None => {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            "couldn't find mcfg table",
                        ));
                    }
                }
            }
        }

        Err(io::Error::new(
            io::ErrorKind::NotFound,
            "couldn't find mcfg table",
        ))
    }

    fn parse<'a>(bytes: &'a [u8]) -> Option<(Mcfg, PcieAllocs<'a>)> {
        if bytes.len() < size_of::<Mcfg>() {
            return None;
        }
        let (header_bytes, allocs_bytes) = bytes.split_at(size_of::<Mcfg>());

        let mcfg_wire =
            plain::from_bytes::<McfgWire>(header_bytes).expect("packed -> align 1, checked size");
        let mcfg = Mcfg::from(*mcfg_wire);
        if mcfg.length as usize != bytes.len() {
            log::warn!("MCFG {mcfg:?} length mismatch, expected {}", bytes.len());
            return None;
        }
        // TODO: Allow invalid bytes not divisible by PcieAlloc?

        let allocs_len = allocs_bytes.len() / size_of::<PcieAlloc>() * size_of::<PcieAlloc>();

        let allocs = plain::slice_from_bytes::<PcieAllocWire>(&allocs_bytes[..allocs_len])
            .expect("packed -> align 1, checked size");
        Some((mcfg, PcieAllocs(allocs)))
    }
}

pub struct Pcie {
    lock: Mutex<()>,
    allocs: Vec<Alloc>,
    pub interrupt_map: Vec<InterruptMap>,
    pub interrupt_map_mask: [u32; 4],
    fallback: Pci,
}
struct Alloc {
    seg: u16,
    start_bus: u8,
    end_bus: u8,
    mem: PhysBorrowed,
}

unsafe impl Send for Pcie {}
unsafe impl Sync for Pcie {}

const BYTES_PER_BUS: usize = 1 << 20;

impl Pcie {
    pub fn new() -> Self {
        match Mcfg::with(Self::from_allocs) {
            Ok(pcie) => pcie,
            Err(acpi_error) => match locate_ecam_dtb(Self::from_allocs) {
                Ok(pcie) => pcie,
                Err(fdt_error) => {
                    log::warn!(
                        "Couldn't retrieve PCIe info, perhaps the kernel is not compiled with \
                        acpi or device tree support? Using the PCI 3.0 configuration space \
                        instead. ACPI error: {:?} FDT error: {:?}",
                        acpi_error,
                        fdt_error
                    );
                    #[cfg(not(any(target_arch = "x86", target_arch = "x86_64")))]
                    log::warn!(
                        "pcid: no device-tree PCI interrupt map; INTx routing is unavailable on ACPI-only boots (issue #283)"
                    );
                    Self {
                        lock: Mutex::new(()),
                        allocs: Vec::new(),
                        fallback: Pci::new(),
                        // Issue #283: without a device tree or ACPI _PRT parsing there is no
                        // PCI INTx routing (for example on an ACPI-only aarch64 boot).
                        interrupt_map: Vec::new(),
                        interrupt_map_mask: [u32::MAX, u32::MAX, u32::MAX, u32::MAX],
                    }
                }
            },
        }
    }

    fn from_allocs(
        allocs: PcieAllocs<'_>,
        interrupt_map: Vec<InterruptMap>,
        interrupt_map_mask: [u32; 4],
    ) -> Result<Pcie, io::Error> {
        let mut allocs = allocs
            .0
            .iter()
            .filter_map(|desc| {
                let desc = PcieAlloc::from(*desc);
                Some(Alloc {
                    seg: desc.seg_group_num,
                    start_bus: desc.start_bus,
                    end_bus: desc.end_bus,
                    mem: PhysBorrowed::map(
                        desc.base_addr.try_into().ok()?,
                        BYTES_PER_BUS
                            * (usize::from(desc.end_bus) - usize::from(desc.start_bus) + 1),
                        Prot::RW,
                        MemoryType::Uncacheable,
                    )
                    .inspect_err(|err| {
                        log::error!(
                            "failed to map seg {} bus {}..={}: {}",
                            { desc.seg_group_num },
                            { desc.start_bus },
                            { desc.end_bus },
                            err
                        )
                    })
                    .ok()?,
                })
            })
            .collect::<Vec<_>>();

        allocs.sort_by_key(|alloc| (alloc.seg, alloc.start_bus));

        Ok(Self {
            lock: Mutex::new(()),
            allocs,
            interrupt_map,
            interrupt_map_mask,
            fallback: Pci::new(),
        })
    }

    fn bus_addr(&self, seg: u16, bus: u8) -> Option<*mut u32> {
        let alloc = match self
            .allocs
            .binary_search_by_key(&(seg, bus), |alloc| (alloc.seg, alloc.start_bus))
        {
            Ok(present_idx) => &self.allocs[present_idx],
            Err(0) => return None,
            Err(above_idx) => {
                let below_alloc = &self.allocs[above_idx - 1];
                if bus > below_alloc.end_bus {
                    return None;
                }
                below_alloc
            }
        };
        let bus_off = bus - alloc.start_bus;
        Some(unsafe {
            alloc
                .mem
                .as_ptr()
                .cast::<u8>()
                .add(usize::from(bus_off) * BYTES_PER_BUS)
                .cast::<u32>()
        })
    }

    fn bus_addr_offset_in_dwords(address: PciAddress, offset: u16) -> usize {
        assert_eq!(offset & 0xFFFC, offset, "pcie offset not dword-aligned");
        assert_eq!(offset & 0x0FFF, offset, "pcie offset larger than 4095");

        (((address.device() as usize) << 15)
            | ((address.function() as usize) << 12)
            | (offset as usize))
            >> 2
    }
    // TODO: A safer interface, using e.g. a VolatileCell or Volatile<'a>. The PhysBorrowed wrapper
    // can possibly deref to or provide a Volatile<T>.
    fn mmio_addr(&self, address: PciAddress, offset: u16) -> Option<*mut u32> {
        assert_eq!(
            address.segment(),
            0,
            "multiple segments not yet implemented"
        );

        let bus_addr = self.bus_addr(address.segment(), address.bus())?;
        Some(unsafe { bus_addr.add(Self::bus_addr_offset_in_dwords(address, offset)) })
    }
}

impl ConfigRegionAccess for Pcie {
    unsafe fn read(&self, address: PciAddress, offset: u16) -> u32 {
        let _guard = self.lock.lock().unwrap();

        match self.mmio_addr(address, offset) {
            Some(addr) => MmioPtr::new(addr).read(),
            None => self.fallback.read(address, offset),
        }
    }

    unsafe fn write(&self, address: PciAddress, offset: u16, value: u32) {
        let _guard = self.lock.lock().unwrap();

        match self.mmio_addr(address, offset) {
            Some(addr) => MmioPtr::new(addr).write(value),
            None => self.fallback.write(address, offset, value),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn device_tree_cells_are_big_endian() {
        assert_eq!(be_u32(&[0x00, 0x00, 0x00, 0x03]), 3);
        assert_eq!(be_u32(&[0x12, 0x34, 0x56, 0x78]), 0x1234_5678);
    }

    /// A 44-byte MCFG header (length 60) and one 16-byte PCIe allocation structure.
    #[rustfmt::skip]
    const MCFG_FIXTURE: [u8; 60] = [
        0x4D, 0x43, 0x46, 0x47, 0x3C, 0x00, 0x00, 0x00, // signature, length=60
        0x01, 0x00, 0x46, 0x45, 0x52, 0x52, 0x49, 0x43, // revision, checksum, oem_id
        0x4D, 0x43, 0x46, 0x47, 0x45, 0x4E, 0x54, 0x52, // oem_table_id
        0x02, 0x00, 0x00, 0x00, 0x54, 0x45, 0x53, 0x54, // oem_revision, creator_id
        0x03, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // creator_revision, reserved
        0x00, 0x00, 0x00, 0x00,                         // reserved
        0x00, 0x00, 0x00, 0xE0, 0x00, 0x00, 0x00, 0x00, // base_addr=0xE000_0000
        0x01, 0x00, 0x02, 0xFE, 0x00, 0x00, 0x00, 0x00, // seg=1, buses 2..=0xFE
    ];

    #[test]
    fn mcfg_fixture_parses_little_endian_fields() {
        let (mcfg, allocs) = Mcfg::parse(&MCFG_FIXTURE).expect("valid MCFG fixture");
        let length = mcfg.length;
        let oem_revision = mcfg.oem_revision;
        let creator_revision = mcfg.creator_revision;
        assert_eq!(length, 60);
        assert_eq!(mcfg.revision, 1);
        assert_eq!(oem_revision, 2);
        assert_eq!(creator_revision, 3);
        assert_eq!(mcfg.oem_id, *b"FERRIC");
        assert_eq!(mcfg.oem_table_id, *b"MCFGENTR");

        assert_eq!(allocs.0.len(), 1);
        let alloc = PcieAlloc::from(allocs.0[0]);
        let base_addr = alloc.base_addr;
        let seg_group_num = alloc.seg_group_num;
        assert_eq!(base_addr, 0xE000_0000);
        assert_eq!(seg_group_num, 1);
        assert_eq!(alloc.start_bus, 2);
        assert_eq!(alloc.end_bus, 0xFE);
    }

    #[test]
    fn mcfg_length_mismatch_is_rejected() {
        let mut bytes = MCFG_FIXTURE;
        bytes[4..8].copy_from_slice(&[0x3B, 0x00, 0x00, 0x00]);
        assert!(Mcfg::parse(&bytes).is_none());
    }

    #[test]
    fn short_mcfg_is_rejected() {
        assert!(Mcfg::parse(&MCFG_FIXTURE[..size_of::<Mcfg>() - 1]).is_none());
    }
}
