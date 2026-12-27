//! The run page: how `Run` hands an exit to the VMM, and how the VMM answers it.
//!
//! Each vCPU fd maps one page shared by the kernel and the VMM. Only its first [`AREA_BYTES`]
//! bytes are used:
//!
//! | Offset | Size | Written by | Field |
//! | --- | --- | --- | --- |
//! | 0 | 4 | kernel | [`VERSION`] |
//! | 4 | 4 | kernel | exit kind: 1 I/O, 2 MMIO, 3 MSR, 4 shutdown, 5 entry failed, 6 interrupted |
//! | 8 | 8 | kernel | reserved, 0 |
//! | 16 | 48 | kernel | the exit's fields (see [`Exit`]) |
//! | 64 | 8 | VMM | completion data, for IN, an MMIO read or RDMSR |
//! | 72 | 4 | VMM | completion flags: bit 0 raises #GP in the guest (an MSR the VMM refuses) |
//! | 76 | 52 | — | reserved, 0 |
//!
//! Integers are little-endian. Neither side trusts the other: the VMM decodes the exit with
//! [`Exit::read`] and the kernel checks the completion against the exit it reported with
//! [`Completion::read`], each from its own copy of the bytes.

use core::mem::{offset_of, size_of};

use simple_endian::Endianize;
use thiserror::Error;

use crate::wire::{field, put};

/// The layout version the kernel writes.
pub const VERSION: u32 = 1;

/// The bytes of the page the layout uses.
pub const AREA_BYTES: usize = 128;

const EXIT_BYTES: usize = 48;
const COMPLETION_BYTES: usize = 64;
const IO_EXIT_BYTES: usize = 12;
const MMIO_EXIT_BYTES: usize = 24;
const MSR_EXIT_BYTES: usize = 16;
const ENTRY_FAILED_BYTES: usize = 8;

const KIND_IO: u32 = 1;
const KIND_MMIO: u32 = 2;
const KIND_MSR: u32 = 3;
const KIND_SHUTDOWN: u32 = 4;
const KIND_ENTRY_FAILED: u32 = 5;
const KIND_INTERRUPTED: u32 = 6;

/// The little-endian layout of the whole run area: header, exit fields and completion.
#[derive(Endianize)]
#[endian(le)]
#[repr(C)]
struct RunAreaLayout {
    version: u32,
    kind: u32,
    reserved: [u8; 8],
    exit: [u8; EXIT_BYTES],
    completion: [u8; COMPLETION_BYTES],
}

/// The little-endian layout of a port I/O exit.
#[derive(Endianize)]
#[endian(le)]
#[repr(C)]
struct IoExitLayout {
    port: u16,
    size: u8,
    input: u8,
    reserved: [u8; 4],
    data: u32,
}

/// The little-endian layout of a guest-physical MMIO exit.
#[derive(Endianize)]
#[endian(le)]
#[repr(C)]
struct MmioExitLayout {
    gpa: u64,
    size: u8,
    write: u8,
    reserved: [u8; 6],
    data: u64,
}

/// The little-endian layout of an MSR exit.
#[derive(Endianize)]
#[endian(le)]
#[repr(C)]
struct MsrExitLayout {
    index: u32,
    write: u8,
    reserved: [u8; 3],
    value: u64,
}

/// The little-endian layout of a failed VM-entry exit.
#[derive(Endianize)]
#[endian(le)]
#[repr(C)]
struct EntryFailedLayout {
    code: u64,
}

/// The little-endian layout of the completion half: data, flags and reserved zero bytes.
#[derive(Endianize)]
#[endian(le)]
#[repr(C)]
struct CompletionLayout {
    data: u64,
    fault: u32,
    reserved: [u8; 52],
}

const _: () = {
    assert!(size_of::<RunAreaLayoutWire>() == AREA_BYTES);
    assert!(offset_of!(RunAreaLayoutWire, version) == 0);
    assert!(offset_of!(RunAreaLayoutWire, kind) == 4);
    assert!(offset_of!(RunAreaLayoutWire, reserved) == 8);
    assert!(offset_of!(RunAreaLayoutWire, exit) == 16);
    assert!(offset_of!(RunAreaLayoutWire, completion) == 64);
    assert!(size_of::<IoExitLayoutWire>() == IO_EXIT_BYTES);
    assert!(offset_of!(IoExitLayoutWire, port) == 0);
    assert!(offset_of!(IoExitLayoutWire, size) == 2);
    assert!(offset_of!(IoExitLayoutWire, input) == 3);
    assert!(offset_of!(IoExitLayoutWire, data) == 8);
    assert!(size_of::<MmioExitLayoutWire>() == MMIO_EXIT_BYTES);
    assert!(offset_of!(MmioExitLayoutWire, gpa) == 0);
    assert!(offset_of!(MmioExitLayoutWire, size) == 8);
    assert!(offset_of!(MmioExitLayoutWire, write) == 9);
    assert!(offset_of!(MmioExitLayoutWire, data) == 16);
    assert!(size_of::<MsrExitLayoutWire>() == MSR_EXIT_BYTES);
    assert!(offset_of!(MsrExitLayoutWire, index) == 0);
    assert!(offset_of!(MsrExitLayoutWire, write) == 4);
    assert!(offset_of!(MsrExitLayoutWire, value) == 8);
    assert!(size_of::<EntryFailedLayoutWire>() == ENTRY_FAILED_BYTES);
    assert!(offset_of!(EntryFailedLayoutWire, code) == 0);
    assert!(size_of::<CompletionLayoutWire>() == COMPLETION_BYTES);
    assert!(offset_of!(CompletionLayoutWire, data) == 0);
    assert!(offset_of!(CompletionLayoutWire, fault) == 8);
    assert!(offset_of!(CompletionLayoutWire, reserved) == 12);
};

impl RunAreaLayout {
    /// Reads the run area from its fixed-size bytes.
    fn read(bytes: &[u8; AREA_BYTES]) -> Self {
        let wire = RunAreaLayoutWire {
            version: field(bytes, offset_of!(RunAreaLayoutWire, version)),
            kind: field(bytes, offset_of!(RunAreaLayoutWire, kind)),
            reserved: field(bytes, offset_of!(RunAreaLayoutWire, reserved)),
            exit: field(bytes, offset_of!(RunAreaLayoutWire, exit)),
            completion: field(bytes, offset_of!(RunAreaLayoutWire, completion)),
        };
        wire.into()
    }

    /// Writes the run area into its fixed-size bytes.
    fn bytes(self) -> [u8; AREA_BYTES] {
        let wire = RunAreaLayoutWire::from(self);
        let mut out = [0; AREA_BYTES];
        put(
            &wire.version,
            &mut out,
            offset_of!(RunAreaLayoutWire, version),
        );
        put(&wire.kind, &mut out, offset_of!(RunAreaLayoutWire, kind));
        put(
            &wire.reserved,
            &mut out,
            offset_of!(RunAreaLayoutWire, reserved),
        );
        put(&wire.exit, &mut out, offset_of!(RunAreaLayoutWire, exit));
        put(
            &wire.completion,
            &mut out,
            offset_of!(RunAreaLayoutWire, completion),
        );
        out
    }
}

impl IoExitLayout {
    /// Reads the I/O exit layout from the start of the exit region.
    fn read(bytes: &[u8]) -> Self {
        let wire = IoExitLayoutWire {
            port: field(bytes, offset_of!(IoExitLayoutWire, port)),
            size: field(bytes, offset_of!(IoExitLayoutWire, size)),
            input: field(bytes, offset_of!(IoExitLayoutWire, input)),
            reserved: field(bytes, offset_of!(IoExitLayoutWire, reserved)),
            data: field(bytes, offset_of!(IoExitLayoutWire, data)),
        };
        wire.into()
    }

    /// The layout's fixed little-endian bytes.
    fn bytes(self) -> [u8; IO_EXIT_BYTES] {
        let wire = IoExitLayoutWire::from(self);
        let mut out = [0; IO_EXIT_BYTES];
        put(&wire.port, &mut out, offset_of!(IoExitLayoutWire, port));
        put(&wire.size, &mut out, offset_of!(IoExitLayoutWire, size));
        put(&wire.input, &mut out, offset_of!(IoExitLayoutWire, input));
        put(
            &wire.reserved,
            &mut out,
            offset_of!(IoExitLayoutWire, reserved),
        );
        put(&wire.data, &mut out, offset_of!(IoExitLayoutWire, data));
        out
    }
}

impl MmioExitLayout {
    /// Reads the MMIO exit layout from the start of the exit region.
    fn read(bytes: &[u8]) -> Self {
        let wire = MmioExitLayoutWire {
            gpa: field(bytes, offset_of!(MmioExitLayoutWire, gpa)),
            size: field(bytes, offset_of!(MmioExitLayoutWire, size)),
            write: field(bytes, offset_of!(MmioExitLayoutWire, write)),
            reserved: field(bytes, offset_of!(MmioExitLayoutWire, reserved)),
            data: field(bytes, offset_of!(MmioExitLayoutWire, data)),
        };
        wire.into()
    }

    /// The layout's fixed little-endian bytes.
    fn bytes(self) -> [u8; MMIO_EXIT_BYTES] {
        let wire = MmioExitLayoutWire::from(self);
        let mut out = [0; MMIO_EXIT_BYTES];
        put(&wire.gpa, &mut out, offset_of!(MmioExitLayoutWire, gpa));
        put(&wire.size, &mut out, offset_of!(MmioExitLayoutWire, size));
        put(&wire.write, &mut out, offset_of!(MmioExitLayoutWire, write));
        put(
            &wire.reserved,
            &mut out,
            offset_of!(MmioExitLayoutWire, reserved),
        );
        put(&wire.data, &mut out, offset_of!(MmioExitLayoutWire, data));
        out
    }
}

impl MsrExitLayout {
    /// Reads the MSR exit layout from the start of the exit region.
    fn read(bytes: &[u8]) -> Self {
        let wire = MsrExitLayoutWire {
            index: field(bytes, offset_of!(MsrExitLayoutWire, index)),
            write: field(bytes, offset_of!(MsrExitLayoutWire, write)),
            reserved: field(bytes, offset_of!(MsrExitLayoutWire, reserved)),
            value: field(bytes, offset_of!(MsrExitLayoutWire, value)),
        };
        wire.into()
    }

    /// The layout's fixed little-endian bytes.
    fn bytes(self) -> [u8; MSR_EXIT_BYTES] {
        let wire = MsrExitLayoutWire::from(self);
        let mut out = [0; MSR_EXIT_BYTES];
        put(&wire.index, &mut out, offset_of!(MsrExitLayoutWire, index));
        put(&wire.write, &mut out, offset_of!(MsrExitLayoutWire, write));
        put(
            &wire.reserved,
            &mut out,
            offset_of!(MsrExitLayoutWire, reserved),
        );
        put(&wire.value, &mut out, offset_of!(MsrExitLayoutWire, value));
        out
    }
}

impl EntryFailedLayout {
    /// Reads the entry-failed layout from the start of the exit region.
    fn read(bytes: &[u8]) -> Self {
        let wire = EntryFailedLayoutWire {
            code: field(bytes, offset_of!(EntryFailedLayoutWire, code)),
        };
        wire.into()
    }

    /// The layout's fixed little-endian bytes.
    fn bytes(self) -> [u8; ENTRY_FAILED_BYTES] {
        let wire = EntryFailedLayoutWire::from(self);
        let mut out = [0; ENTRY_FAILED_BYTES];
        put(
            &wire.code,
            &mut out,
            offset_of!(EntryFailedLayoutWire, code),
        );
        out
    }
}

impl CompletionLayout {
    /// Reads the completion layout from the start of the completion region.
    fn read(bytes: &[u8]) -> Self {
        let wire = CompletionLayoutWire {
            data: field(bytes, offset_of!(CompletionLayoutWire, data)),
            fault: field(bytes, offset_of!(CompletionLayoutWire, fault)),
            reserved: field(bytes, offset_of!(CompletionLayoutWire, reserved)),
        };
        wire.into()
    }

    /// The layout's fixed little-endian bytes.
    fn bytes(self) -> [u8; COMPLETION_BYTES] {
        let wire = CompletionLayoutWire::from(self);
        let mut out = [0; COMPLETION_BYTES];
        put(&wire.data, &mut out, offset_of!(CompletionLayoutWire, data));
        put(
            &wire.fault,
            &mut out,
            offset_of!(CompletionLayoutWire, fault),
        );
        put(
            &wire.reserved,
            &mut out,
            offset_of!(CompletionLayoutWire, reserved),
        );
        out
    }
}

/// Copies one exit variant's bytes into the zero-filled exit region.
fn exit_region<const N: usize>(bytes: [u8; N]) -> [u8; EXIT_BYTES] {
    let mut exit = [0; EXIT_BYTES];
    exit[..N].copy_from_slice(&bytes);
    exit
}

/// An exit the VMM must handle.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Exit {
    /// Port I/O. For OUT, `data` holds the value written; IN needs a [`Completion`].
    Io {
        /// The port.
        port: u16,
        /// The access size: 1, 2 or 4.
        size: u8,
        /// IN (true) or OUT (false).
        input: bool,
        /// The value written by OUT.
        data: u32,
    },
    /// An access to guest-physical memory no slot maps. For writes, `data` holds the value;
    /// reads need a [`Completion`].
    Mmio {
        /// The guest-physical address.
        gpa: u64,
        /// The access size: 1, 2, 4 or 8.
        size: u8,
        /// A write (true) or read (false).
        write: bool,
        /// The value written.
        data: u64,
    },
    /// An MSR access the kernel does not handle. WRMSR carries the value; RDMSR needs a
    /// [`Completion`]. Either may be refused with [`Completion::fault`].
    Msr {
        /// The MSR.
        index: u32,
        /// WRMSR (true) or RDMSR (false).
        write: bool,
        /// The value written.
        value: u64,
    },
    /// The guest shut down (for example a triple fault).
    Shutdown,
    /// VM entry failed; `code` is the backend's reason (the VMX instruction error or exit
    /// reason, or the SVM exit code).
    EntryFailed {
        /// The reason.
        code: u64,
    },
    /// A signal interrupted `Run` before an exit.
    Interrupted,
}

impl Exit {
    /// Whether the VMM must write completion data before the next `Run`.
    pub const fn needs_data(&self) -> bool {
        matches!(
            self,
            Self::Io { input: true, .. }
                | Self::Mmio { write: false, .. }
                | Self::Msr { write: false, .. }
        )
    }

    /// Writes the exit into `area` (the first [`AREA_BYTES`] of the run page), clearing the
    /// completion fields.
    pub fn write(&self, area: &mut [u8; AREA_BYTES]) {
        let (kind, exit) = match *self {
            Self::Io {
                port,
                size,
                input,
                data,
            } => (
                KIND_IO,
                exit_region(
                    IoExitLayout {
                        port,
                        size,
                        input: u8::from(input),
                        reserved: [0; 4],
                        data,
                    }
                    .bytes(),
                ),
            ),
            Self::Mmio {
                gpa,
                size,
                write,
                data,
            } => (
                KIND_MMIO,
                exit_region(
                    MmioExitLayout {
                        gpa,
                        size,
                        write: u8::from(write),
                        reserved: [0; 6],
                        data,
                    }
                    .bytes(),
                ),
            ),
            Self::Msr {
                index,
                write,
                value,
            } => (
                KIND_MSR,
                exit_region(
                    MsrExitLayout {
                        index,
                        write: u8::from(write),
                        reserved: [0; 3],
                        value,
                    }
                    .bytes(),
                ),
            ),
            Self::Shutdown => (KIND_SHUTDOWN, [0; EXIT_BYTES]),
            Self::EntryFailed { code } => (
                KIND_ENTRY_FAILED,
                exit_region(EntryFailedLayout { code }.bytes()),
            ),
            Self::Interrupted => (KIND_INTERRUPTED, [0; EXIT_BYTES]),
        };
        *area = RunAreaLayout {
            version: VERSION,
            kind,
            reserved: [0; 8],
            exit,
            completion: [0; COMPLETION_BYTES],
        }
        .bytes();
    }

    /// The exit an area holds.
    ///
    /// # Errors
    ///
    /// [`RunError::Version`] for another layout version, [`RunError::Kind`] for an unknown
    /// kind, [`RunError::Size`] for an access size the kind does not allow, and
    /// [`RunError::Reserved`] when a field the kind does not use is not zero.
    pub fn read(area: &[u8; AREA_BYTES]) -> Result<Self, RunError> {
        let layout = RunAreaLayout::read(area);
        if layout.version != VERSION {
            return Err(RunError::Version);
        }
        let exit = match layout.kind {
            KIND_IO => {
                let io = IoExitLayout::read(&layout.exit);
                Self::Io {
                    port: io.port,
                    size: io_size(io.size)?,
                    input: flag(io.input)?,
                    data: io.data,
                }
            }
            KIND_MMIO => {
                let mmio = MmioExitLayout::read(&layout.exit);
                Self::Mmio {
                    gpa: mmio.gpa,
                    size: mmio_size(mmio.size)?,
                    write: flag(mmio.write)?,
                    data: mmio.data,
                }
            }
            KIND_MSR => {
                let msr = MsrExitLayout::read(&layout.exit);
                Self::Msr {
                    index: msr.index,
                    write: flag(msr.write)?,
                    value: msr.value,
                }
            }
            KIND_SHUTDOWN => Self::Shutdown,
            KIND_ENTRY_FAILED => Self::EntryFailed {
                code: EntryFailedLayout::read(&layout.exit).code,
            },
            KIND_INTERRUPTED => Self::Interrupted,
            _ => return Err(RunError::Kind),
        };
        // Everything but the completion fields must be exactly what `write` produces.
        let mut canonical = [0; AREA_BYTES];
        exit.write(&mut canonical);
        if canonical[..64] != area[..64] {
            return Err(RunError::Reserved);
        }
        Ok(exit)
    }
}

/// The VMM's answer to an exit.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Completion {
    /// The value for IN, an MMIO read or RDMSR.
    pub data: u64,
    /// Raise #GP in the guest instead (MSR exits only).
    pub fault: bool,
}

impl Completion {
    /// Writes the completion fields of `area`.
    pub fn write(&self, area: &mut [u8; AREA_BYTES]) {
        let completion = CompletionLayout {
            data: self.data,
            fault: u32::from(self.fault),
            reserved: [0; 52],
        }
        .bytes();
        let at = offset_of!(RunAreaLayoutWire, completion);
        area[at..at + COMPLETION_BYTES].copy_from_slice(&completion);
    }

    /// The completion for `exit` in `area`.
    ///
    /// # Errors
    ///
    /// [`RunError::Reserved`] when an unknown flag or reserved byte is set,
    /// [`RunError::Fault`] when a fault answers an exit other than an MSR access, and
    /// [`RunError::DataTooWide`] when the data does not fit the access size.
    pub fn read(area: &[u8; AREA_BYTES], exit: &Exit) -> Result<Self, RunError> {
        let at = offset_of!(RunAreaLayoutWire, completion);
        let layout = CompletionLayout::read(&area[at..]);
        if layout.fault & !1 != 0 || layout.reserved.iter().any(|&b| b != 0) {
            return Err(RunError::Reserved);
        }
        let completion = Self {
            data: layout.data,
            fault: layout.fault == 1,
        };
        if completion.fault && !matches!(exit, Exit::Msr { .. }) {
            return Err(RunError::Fault);
        }
        let size = match *exit {
            Exit::Io { size, .. } | Exit::Mmio { size, .. } => size,
            _ => 8,
        };
        if size < 8 && completion.data >> (8 * u32::from(size)) != 0 {
            return Err(RunError::DataTooWide);
        }
        Ok(completion)
    }
}

fn flag(byte: u8) -> Result<bool, RunError> {
    match byte {
        0 => Ok(false),
        1 => Ok(true),
        _ => Err(RunError::Reserved),
    }
}

fn io_size(size: u8) -> Result<u8, RunError> {
    match size {
        1 | 2 | 4 => Ok(size),
        _ => Err(RunError::Size),
    }
}

fn mmio_size(size: u8) -> Result<u8, RunError> {
    match size {
        1 | 2 | 4 | 8 => Ok(size),
        _ => Err(RunError::Size),
    }
}

/// Why a run-page area was refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Error)]
#[non_exhaustive]
pub enum RunError {
    /// The layout version is not [`VERSION`].
    #[error("unknown run page version")]
    Version,
    /// The exit kind is unknown.
    #[error("unknown exit kind")]
    Kind,
    /// The access size is not one the exit kind allows.
    #[error("invalid access size in the run page")]
    Size,
    /// A reserved field or flag is set.
    #[error("a reserved run page field is set")]
    Reserved,
    /// A fault answers an exit that cannot fault.
    #[error("only MSR exits can be answered with a fault")]
    Fault,
    /// The completion data does not fit the access size.
    #[error("completion data is wider than the access")]
    DataTooWide,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn exits() -> [Exit; 8] {
        [
            Exit::Io {
                port: 0x3f8,
                size: 1,
                input: false,
                data: 0x41,
            },
            Exit::Io {
                port: 0xcfc,
                size: 4,
                input: true,
                data: 0,
            },
            Exit::Mmio {
                gpa: 0xfe00_0000,
                size: 8,
                write: true,
                data: u64::MAX,
            },
            Exit::Mmio {
                gpa: 0xfe00_1000,
                size: 2,
                write: false,
                data: 0,
            },
            Exit::Msr {
                index: 0x8b,
                write: false,
                value: 0,
            },
            Exit::Shutdown,
            Exit::EntryFailed { code: 0x8000_0021 },
            Exit::Interrupted,
        ]
    }

    #[test]
    fn exits_round_trip() {
        for exit in exits() {
            let mut area = [0; AREA_BYTES];
            exit.write(&mut area);
            assert_eq!(Exit::read(&area), Ok(exit));
        }
        assert!(exits()[1].needs_data() && exits()[3].needs_data() && exits()[4].needs_data());
        assert!(!exits()[0].needs_data() && !exits()[2].needs_data());
    }

    #[test]
    fn bad_areas_are_refused() {
        let mut area = [0; AREA_BYTES];
        exits()[0].write(&mut area);
        let mut bad = area;
        bad[0] = 2;
        assert_eq!(Exit::read(&bad), Err(RunError::Version));
        let mut bad = area;
        bad[4] = 9;
        assert_eq!(Exit::read(&bad), Err(RunError::Kind));
        let mut bad = area;
        bad[18] = 3;
        assert_eq!(Exit::read(&bad), Err(RunError::Size));
        let mut bad = area;
        bad[19] = 2;
        assert_eq!(Exit::read(&bad), Err(RunError::Reserved));
        let mut bad = area;
        bad[40] = 1;
        assert_eq!(Exit::read(&bad), Err(RunError::Reserved));
        // The completion half is the VMM's and is not checked here.
        let mut answered = area;
        answered[64] = 0xff;
        assert_eq!(Exit::read(&answered), Ok(exits()[0]));
    }

    #[test]
    fn completions_are_checked_against_the_exit() {
        let mut area = [0; AREA_BYTES];
        let read16 = exits()[3];
        read16.write(&mut area);
        Completion {
            data: 0xbeef,
            fault: false,
        }
        .write(&mut area);
        assert_eq!(
            Completion::read(&area, &read16),
            Ok(Completion {
                data: 0xbeef,
                fault: false
            })
        );
        Completion {
            data: 0x1_0000,
            fault: false,
        }
        .write(&mut area);
        assert_eq!(Completion::read(&area, &read16), Err(RunError::DataTooWide));
        Completion {
            data: 0,
            fault: true,
        }
        .write(&mut area);
        assert_eq!(Completion::read(&area, &read16), Err(RunError::Fault));
        let rdmsr = exits()[4];
        assert_eq!(
            Completion::read(&area, &rdmsr),
            Ok(Completion {
                data: 0,
                fault: true
            })
        );
        area[100] = 1;
        assert_eq!(Completion::read(&area, &rdmsr), Err(RunError::Reserved));
    }

    #[test]
    fn run_area_has_literal_little_endian_bytes() {
        let exit = Exit::Mmio {
            gpa: 0x1122_3344_5566_7788,
            size: 8,
            write: true,
            data: 0x99aa_bbcc_ddee_ff00,
        };
        let fixture = [
            0x01, 0x00, 0x00, 0x00, 0x02, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x00, // version, kind, reserved
            0x88, 0x77, 0x66, 0x55, 0x44, 0x33, 0x22, 0x11, 0x08, 0x01, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x00, // gpa, size, write, reserved
            0x00, 0xff, 0xee, 0xdd, 0xcc, 0xbb, 0xaa, 0x99, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x00, // data, exit padding
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x00, // exit padding
            0x08, 0x07, 0x06, 0x05, 0x04, 0x03, 0x02, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x00, // completion data, fault, reserved
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x00, // completion reserved
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x00, // completion reserved
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x00, // completion reserved
        ];
        let mut area = [0xff; AREA_BYTES];
        exit.write(&mut area);
        assert_eq!(&area[..64], &fixture[..64]);
        Completion {
            data: 0x0102_0304_0506_0708,
            fault: false,
        }
        .write(&mut area);
        assert_eq!(area, fixture);
        assert_eq!(Exit::read(&area), Ok(exit));
        assert_eq!(
            Completion::read(&area, &exit),
            Ok(Completion {
                data: 0x0102_0304_0506_0708,
                fault: false,
            })
        );
        let layout = RunAreaLayout::read(&fixture);
        assert_eq!(layout.version, VERSION);
        assert_eq!(layout.kind, KIND_MMIO);
        assert_eq!(layout.reserved, [0; 8]);
        assert_eq!(layout.bytes(), fixture);
    }

    #[test]
    fn exit_records_have_literal_little_endian_bytes() {
        let io = IoExitLayout {
            port: 0x3f8,
            size: 1,
            input: 1,
            reserved: [0; 4],
            data: 0x1122_3344,
        };
        let io_fixture = [
            0xf8, 0x03, // port
            0x01, // size
            0x01, // input
            0x00, 0x00, 0x00, 0x00, // reserved
            0x44, 0x33, 0x22, 0x11, // data
        ];
        assert_eq!(io.bytes(), io_fixture);
        let decoded = IoExitLayout::read(&io_fixture);
        assert_eq!(
            (decoded.port, decoded.size, decoded.input, decoded.data),
            (0x3f8, 1, 1, 0x1122_3344)
        );
        assert_eq!(decoded.reserved, [0; 4]);

        let mmio = MmioExitLayout {
            gpa: 0x0102_0304_0506_0708,
            size: 4,
            write: 1,
            reserved: [0; 6],
            data: 0x1112_1314_1516_1718,
        };
        let mmio_fixture = [
            0x08, 0x07, 0x06, 0x05, 0x04, 0x03, 0x02, 0x01, // gpa
            0x04, // size
            0x01, // write
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // reserved
            0x18, 0x17, 0x16, 0x15, 0x14, 0x13, 0x12, 0x11, // data
        ];
        assert_eq!(mmio.bytes(), mmio_fixture);
        let decoded = MmioExitLayout::read(&mmio_fixture);
        assert_eq!(
            (decoded.gpa, decoded.size, decoded.write, decoded.data),
            (0x0102_0304_0506_0708, 4, 1, 0x1112_1314_1516_1718)
        );
        assert_eq!(decoded.reserved, [0; 6]);

        let msr = MsrExitLayout {
            index: 0x1122_3344,
            write: 1,
            reserved: [0; 3],
            value: 0x0102_0304_0506_0708,
        };
        let msr_fixture = [
            0x44, 0x33, 0x22, 0x11, // index
            0x01, // write
            0x00, 0x00, 0x00, // reserved
            0x08, 0x07, 0x06, 0x05, 0x04, 0x03, 0x02, 0x01, // value
        ];
        assert_eq!(msr.bytes(), msr_fixture);
        let decoded = MsrExitLayout::read(&msr_fixture);
        assert_eq!(
            (decoded.index, decoded.write, decoded.value),
            (0x1122_3344, 1, 0x0102_0304_0506_0708)
        );
        assert_eq!(decoded.reserved, [0; 3]);

        let failed = EntryFailedLayout {
            code: 0x1122_3344_5566_7788,
        };
        let failed_fixture = [
            0x88, 0x77, 0x66, 0x55, 0x44, 0x33, 0x22, 0x11, // code
        ];
        assert_eq!(failed.bytes(), failed_fixture);
        assert_eq!(
            EntryFailedLayout::read(&failed_fixture).code,
            0x1122_3344_5566_7788
        );
    }

    #[test]
    fn completion_record_has_literal_little_endian_bytes() {
        let completion = CompletionLayout {
            data: 0x0102_0304_0506_0708,
            fault: 1,
            reserved: [0; 52],
        };
        let fixture = [
            0x08, 0x07, 0x06, 0x05, 0x04, 0x03, 0x02, 0x01, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x00, // data, fault, reserved
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x00, // reserved
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x00, // reserved
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x00, // reserved
        ];
        assert_eq!(completion.bytes(), fixture);
        let decoded = CompletionLayout::read(&fixture);
        assert_eq!(decoded.data, 0x0102_0304_0506_0708);
        assert_eq!(decoded.fault, 1);
        assert_eq!(decoded.reserved, [0; 52]);
    }
}
