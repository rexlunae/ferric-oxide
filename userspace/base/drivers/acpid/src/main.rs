#![feature(once_cell_try)]

use std::ops::ControlFlow;
use std::sync::Arc;

use ::acpi::aml::op_region::{RegionHandler, RegionSpace};
use event::{EventFlags, RawEventQueue};
use redox_scheme::Socket;
use redox_scheme::scheme::register_sync_scheme;
use scheme_utils::Blocking;
use simple_endian::{Endianize, FromSlice};

mod acpi;
mod aml_physmem;
#[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
mod ec;

mod scheme;

use libredox::Fd;
use syscall::flag::{AcpiVerb, CallFlags};

/// One RSDT entry: the little-endian physical address of an SDT.
#[derive(Endianize, Clone, Copy, Debug, PartialEq, Eq)]
#[endian(le)]
#[repr(C)]
struct RsdtEntry {
    address: u32,
}

const _: () = {
    assert!(size_of::<RsdtEntryWire>() == 4);
    assert!(std::mem::offset_of!(RsdtEntryWire, address) == 0);
};

impl RsdtEntry {
    fn from_bytes(bytes: &[u8]) -> Self {
        let wire = RsdtEntryWire {
            address: read_field(bytes, std::mem::offset_of!(RsdtEntryWire, address)),
        };
        Self::from(wire)
    }
}

/// One XSDT entry: the little-endian physical address of an SDT.
#[derive(Endianize, Clone, Copy, Debug, PartialEq, Eq)]
#[endian(le)]
#[repr(C)]
struct XsdtEntry {
    address: u64,
}

const _: () = {
    assert!(size_of::<XsdtEntryWire>() == 8);
    assert!(std::mem::offset_of!(XsdtEntryWire, address) == 0);
};

impl XsdtEntry {
    fn from_bytes(bytes: &[u8]) -> Self {
        let wire = XsdtEntryWire {
            address: read_field(bytes, std::mem::offset_of!(XsdtEntryWire, address)),
        };
        Self::from(wire)
    }
}

/// Reads one endian-wrapped field at `offset` in `bytes`.
fn read_field<T: FromSlice>(bytes: &[u8], offset: usize) -> T {
    T::read_from_slice(
        bytes
            .get(offset..)
            .expect("a wire field starts inside its fixed-size record"),
    )
    .expect("a wire field fits its fixed-size record")
}

/// Decodes RSDT entries as physical addresses.
fn rsdt_addresses(data: &[u8]) -> impl Iterator<Item = u64> + '_ {
    data.chunks(size_of::<RsdtEntryWire>())
        .map(RsdtEntry::from_bytes)
        .map(|entry| u64::from(entry.address))
}

/// Decodes XSDT entries as physical addresses.
fn xsdt_addresses(data: &[u8]) -> impl Iterator<Item = u64> + '_ {
    data.chunks(size_of::<XsdtEntryWire>())
        .map(XsdtEntry::from_bytes)
        .map(|entry| entry.address)
}

fn daemon(daemon: daemon::Daemon) -> ! {
    common::setup_logging(
        "misc",
        "acpi",
        "acpid",
        common::output_level(),
        common::file_level(),
    );

    log::info!("acpid start");

    let kernel_acpi_handle = Fd::open("/scheme/kernel.acpi", libredox::flag::O_CLOEXEC, 0)
        .expect("acpid: failed to open kernel ACPI handle");

    let rxsdt_raw_data: Arc<[u8]> = {
        let len = kernel_acpi_handle
            .call_ro(&mut [], CallFlags::READ, &[AcpiVerb::ReadRxsdt as u64])
            .expect("acpid: failed to get rxsdt length");
        let mut buf = vec![0_u8; len];
        kernel_acpi_handle
            .call_ro(&mut buf, CallFlags::READ, &[AcpiVerb::ReadRxsdt as u64])
            .expect("acpid: failed to read rxsdt");
        buf.into()
    };

    if rxsdt_raw_data.is_empty() {
        log::info!("System doesn't use ACPI");
        daemon.ready();
        std::process::exit(0);
    }

    let sdt = self::acpi::Sdt::new(rxsdt_raw_data).expect("acpid: failed to parse [RX]SDT");

    let mut thirty_two_bit;
    let mut sixty_four_bit;

    let physaddrs_iter = match &sdt.signature {
        b"RSDT" => {
            thirty_two_bit = rsdt_addresses(sdt.data());

            &mut thirty_two_bit as &mut dyn Iterator<Item = u64>
        }
        b"XSDT" => {
            sixty_four_bit = xsdt_addresses(sdt.data());

            &mut sixty_four_bit as &mut dyn Iterator<Item = u64>
        }
        _ => panic!("acpid: expected [RX]SDT from kernel to be either of those"),
    };

    let region_handlers: Vec<(RegionSpace, Box<dyn RegionHandler + 'static>)> = vec![
        #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
        (RegionSpace::EmbeddedControl, Box::new(ec::Ec::new())),
    ];
    let acpi_context = self::acpi::AcpiContext::init(physaddrs_iter, region_handlers);

    // TODO: I/O permission bitmap?
    #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
    common::acquire_port_io_rights().expect("acpid: failed to set I/O privilege level to Ring 3");

    let shutdown_pipe = kernel_acpi_handle
        .openat("kstop", libredox::flag::O_CLOEXEC, 0)
        .expect("acpid: failed to open kstop handle");

    let mut event_queue = RawEventQueue::new().expect("acpid: failed to create event queue");
    let socket = Socket::nonblock().expect("acpid: failed to create disk scheme");

    let mut scheme = self::scheme::AcpiScheme::new(&acpi_context, &socket);
    let mut handler = Blocking::new(&socket, 16);

    event_queue
        .subscribe(shutdown_pipe.raw() as usize, 0, EventFlags::READ)
        .expect("acpid: failed to register shutdown pipe for event queue");
    event_queue
        .subscribe(socket.inner().raw(), 1, EventFlags::READ)
        .expect("acpid: failed to register scheme socket for event queue");

    register_sync_scheme(&socket, "acpi", &mut scheme)
        .expect("acpid: failed to register acpi scheme to namespace");

    libredox::call::setrens(0, 0).expect("acpid: failed to enter null namespace");

    daemon.ready();
    log::info!("acpid ready");

    let mut mounted = true;
    while mounted {
        let Some(event) = event_queue
            .next()
            .transpose()
            .expect("acpid: failed to read event file")
        else {
            break;
        };

        if event.fd == socket.inner().raw() {
            loop {
                match handler
                    .process_requests_nonblocking(&mut scheme)
                    .expect("acpid: failed to process requests")
                {
                    ControlFlow::Continue(()) => {}
                    ControlFlow::Break(()) => break,
                }
            }
        } else if event.fd == shutdown_pipe.raw() {
            if shutdown_pipe
                .call_ro(
                    &mut [],
                    CallFlags::empty(),
                    &[AcpiVerb::CheckShutdown as u64],
                )
                .expect("acpid: failed to get shutdown status")
                == 0
            {
                continue;
            }
            log::info!("Received shutdown request from kernel.");
            mounted = false;
        } else {
            log::debug!("Received request to unknown fd: {}", event.fd);
            continue;
        }
    }

    drop(shutdown_pipe);
    drop(event_queue);

    acpi_context.set_global_s_state(5);

    unreachable!("System should have shut down before this is entered");
}

fn main() {
    common::init();
    daemon::Daemon::new(daemon);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wire_bytes<T: FromSlice>(value: T) -> Vec<u8> {
        let mut bytes = Vec::new();
        value
            .write_to_extend(&mut bytes)
            .expect("a wire value fits its vector");
        bytes
    }

    #[test]
    fn rsdt_entries_decode_and_reencode_literal_bytes() {
        let fixture = [
            0x34, 0x12, 0x00, 0x00, // 0x0000_1234
            0x00, 0x00, 0x80, 0x00, // 0x0080_0000
        ];
        assert_eq!(
            rsdt_addresses(&fixture).collect::<Vec<_>>(),
            [0x1234, 0x0080_0000]
        );

        let encoded: Vec<u8> = [0x1234_u32, 0x0080_0000]
            .into_iter()
            .flat_map(|address| {
                let wire = RsdtEntryWire::from(RsdtEntry { address });
                wire_bytes(wire.address)
            })
            .collect();
        assert_eq!(encoded, fixture);
    }

    #[test]
    fn xsdt_entries_decode_and_reencode_literal_bytes() {
        let fixture = [
            0x00, 0x10, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // 0x0000_0000_0000_1000
            0xEF, 0xBE, 0xAD, 0xDE, 0x00, 0x00, 0x00, 0x00, // 0x0000_0000_DEAD_BEEF
        ];
        assert_eq!(
            xsdt_addresses(&fixture).collect::<Vec<_>>(),
            [0x1000, 0xDEAD_BEEF]
        );

        let encoded: Vec<u8> = [0x1000_u64, 0xDEAD_BEEF]
            .into_iter()
            .flat_map(|address| {
                let wire = XsdtEntryWire::from(XsdtEntry { address });
                wire_bytes(wire.address)
            })
            .collect();
        assert_eq!(encoded, fixture);
    }
}
