//! Clean-room Linux ABI definitions shared by Ferric Oxide's kernel, loaders,
//! and Linux ABI filesystem daemons.
//!
//! This crate targets both `x86_64` and `aarch64` Linux userland ABIs from day
//! one. It is `#![no_std]` and `#![forbid(unsafe_code)]`, with optional heap
//! helpers behind the `alloc` feature.
//!
//! # Specification References
//!
//! All layouts, constants, syscall numbers, and filesystem contracts in this
//! crate are written clean-room from published specifications:
//!
//! - System V Application Binary Interface, AMD64 Architecture Processor
//!   Supplement (ELF64, `SYSCALL`, initial process stack, `auxv`).
//! - Procedure Call Standard for the Arm 64-bit Architecture (AAPCS64) and ELF
//!   for the Arm 64-bit Architecture (`SVC #0`, `TPIDR_EL0`).
//! - Linux `man-pages`: `syscall(2)`, `syscalls(2)`, `execve(2)`, `mmap(2)`,
//!   `futex(2)`, `arch_prctl(2)`, `errno(3)`, `elf(5)`, `proc(5)`, `sysfs(5)`.
//!
//! # Examples
//!
//! ```
//! use ferric_linux_abi::{
//!     Abi,
//!     arch::{Arch, LinuxSyscall, x86_64, aarch64},
//!     errno::LinuxErrno,
//! };
//!
//! assert_eq!(LinuxSyscall::decode(Arch::X86_64, x86_64::nr::WRITE), Some(LinuxSyscall::Write));
//! assert_eq!(LinuxSyscall::decode(Arch::Aarch64, aarch64::nr::WRITE), Some(LinuxSyscall::Write));
//! assert_eq!(LinuxErrno::ENOSYS.to_syscall_ret(), (-38_isize) as usize);
//! assert_eq!(Abi::from_wire(Abi::Linux.to_wire()), Ok(Abi::Linux));
//! ```

#![no_std]
#![deny(missing_docs)]
#![forbid(unsafe_code)]

#[cfg(feature = "alloc")]
extern crate alloc;

pub mod arch;
pub mod drm_evdev;
pub mod elf;
pub mod errno;
pub mod fs;
pub mod ipc;
pub mod proc;
pub mod types;

use thiserror::Error;

/// Execution ABI personality of a Ferric Oxide kernel context.
///
/// Native processes default to [`Abi::Redox`]. Linux ELF binaries start with
/// [`Abi::Linux`], configured through the `kernel.proc` context ABI handle
/// before entering userspace.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum Abi {
    /// Native Redox/Ferric system call ABI.
    #[default]
    Redox = 0,
    /// Linux `x86_64` / `aarch64` system call ABI.
    Linux = 1,
}

/// Wire decoding error for [`Abi`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Error)]
#[error("unknown execution ABI tag {raw}")]
pub struct InvalidAbi {
    /// The unrecognized byte received over the `proc:<id>/abi` interface.
    pub raw: u8,
}

impl Abi {
    /// Encodes the personality as a single byte for `proc:<id>/abi`.
    pub const fn to_wire(self) -> u8 {
        self as u8
    }

    /// Decodes a personality byte read from `proc:<id>/abi`.
    ///
    /// # Errors
    ///
    /// Returns [`InvalidAbi`] if `raw` is not a recognized ABI tag.
    pub const fn from_wire(raw: u8) -> Result<Self, InvalidAbi> {
        match raw {
            0 => Ok(Self::Redox),
            1 => Ok(Self::Linux),
            _ => Err(InvalidAbi { raw }),
        }
    }
}

/// Configuration written to `proc:<id>/abi` to select a context's execution
/// personality, initial Linux `brk(2)` program break, inherited `umask`,
/// upper-table handles (`ns_fd`, `cwd_fd`, `proc_fd`), and initial CWD path.
///
/// Accepts three wire encodings:
/// - 1 byte: `[abi]` (all other fields default)
/// - 9 bytes: `[abi, initial_brk_le_u64]`
/// - Extended v2 (`>= 40` bytes): 40-byte little-endian header followed by
///   optional UTF-8 initial CWD bytes (trailing slice returned by
///   [`AbiConfig::from_wire_with_cwd`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AbiConfig {
    /// Target execution ABI personality.
    pub abi: Abi,
    /// Initial `brk(2)` address (page-aligned end of the executable's highest
    /// `PT_LOAD` segment, or `0` to allocate lazily).
    pub initial_brk: u64,
    /// Inherited POSIX file mode creation mask (`0o022` by default).
    pub umask: u32,
    /// Upper-table handle for the process's Redox namespace (`initnsmgr`), or
    /// `None` if not supplied.
    pub ns_fd: Option<u64>,
    /// Upper-table handle for the process's initial working directory, or
    /// `None` if not supplied.
    pub cwd_fd: Option<u64>,
    /// Upper-table handle for the process's `procmgr` handle, or `None`.
    pub proc_fd: Option<u64>,
}

/// Wire decoding error for [`AbiConfig`] or [`AbiStatus`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Error)]
pub enum AbiWireError {
    /// Payload length did not match a recognized wire encoding.
    #[error("invalid proc:<id>/abi payload length {len}")]
    InvalidLength {
        /// The supplied byte length.
        len: usize,
    },
    /// First byte was not a valid [`Abi`] tag.
    #[error(transparent)]
    InvalidAbi(#[from] InvalidAbi),
    /// Status or header flag byte was unrecognized.
    #[error("invalid flag byte {raw}")]
    InvalidFlag {
        /// The unrecognized flag byte.
        raw: u8,
    },
    /// Trailing CWD bytes in an extended v2 payload were not valid UTF-8.
    #[error("invalid UTF-8 cwd in proc:<id>/abi payload")]
    InvalidCwdUtf8,
}

const ABI_CONFIG_V2_FLAG: u8 = 0x01;
const ABI_CONFIG_NONE_FD: u64 = u64::MAX;

impl AbiConfig {
    /// Size of the compact 9-byte wire representation.
    pub const WIRE_LEN: usize = 9;
    /// Size of the fixed header in the extended v2 wire representation.
    pub const EXTENDED_HEADER_LEN: usize = 40;

    /// Constructs a new compact ABI configuration with default `umask` (`0o022`)
    /// and no upper-table descriptors.
    pub const fn new(abi: Abi, initial_brk: u64) -> Self {
        Self {
            abi,
            initial_brk,
            umask: 0o022,
            ns_fd: None,
            cwd_fd: None,
            proc_fd: None,
        }
    }

    /// Encodes `self` into the compact 9-byte little-endian payload for
    /// `proc:<id>/abi`.
    pub const fn to_wire(self) -> [u8; Self::WIRE_LEN] {
        let b = self.initial_brk.to_le_bytes();
        [
            self.abi.to_wire(),
            b[0],
            b[1],
            b[2],
            b[3],
            b[4],
            b[5],
            b[6],
            b[7],
        ]
    }

    /// Encodes `self` into the 40-byte fixed header of the extended v2 wire
    /// format. Callers may append UTF-8 CWD bytes directly after this header.
    pub fn to_extended_header(self) -> [u8; Self::EXTENDED_HEADER_LEN] {
        use simple_endian::LittleEndian;

        let mut out = [0u8; Self::EXTENDED_HEADER_LEN];
        out[0] = self.abi.to_wire();
        out[1] = ABI_CONFIG_V2_FLAG;
        let put_u32 = |buf: &mut [u8], off: usize, v: u32| {
            let le = LittleEndian::from(v);
            if let Some(dst) = buf.get_mut(off..off.saturating_add(4)) {
                dst.copy_from_slice(&le.to_bits().to_ne_bytes());
            }
        };
        let put_u64 = |buf: &mut [u8], off: usize, v: u64| {
            let le = LittleEndian::from(v);
            if let Some(dst) = buf.get_mut(off..off.saturating_add(8)) {
                dst.copy_from_slice(&le.to_bits().to_ne_bytes());
            }
        };
        put_u32(&mut out, 4, self.umask & 0o777);
        put_u64(&mut out, 8, self.initial_brk);
        put_u64(&mut out, 16, self.ns_fd.unwrap_or(ABI_CONFIG_NONE_FD));
        put_u64(&mut out, 24, self.cwd_fd.unwrap_or(ABI_CONFIG_NONE_FD));
        put_u64(&mut out, 32, self.proc_fd.unwrap_or(ABI_CONFIG_NONE_FD));
        out
    }

    /// Encodes `self` together with an optional UTF-8 `cwd` path into a heap
    /// buffer suitable for writing to `proc:<id>/abi`.
    #[cfg(feature = "alloc")]
    pub fn to_wire_extended(self, cwd: Option<&[u8]>) -> alloc::vec::Vec<u8> {
        let header = self.to_extended_header();
        let cwd_bytes = cwd.unwrap_or(&[]);
        let mut out = alloc::vec::Vec::with_capacity(header.len().saturating_add(cwd_bytes.len()));
        out.extend_from_slice(&header);
        out.extend_from_slice(cwd_bytes);
        out
    }

    /// Decodes a 1-byte, 9-byte, or extended v2 (`>= 40`-byte) payload written
    /// to `proc:<id>/abi`, returning `(config, optional_cwd)`.
    ///
    /// # Errors
    ///
    /// Returns [`AbiWireError`] if the payload length, ABI tag, flag byte, or
    /// trailing UTF-8 CWD slice is invalid.
    pub fn from_wire_with_cwd(bytes: &[u8]) -> Result<(Self, Option<&str>), AbiWireError> {
        use simple_endian::LittleEndian;

        let read_u32 = |off: usize| -> Result<u32, AbiWireError> {
            let slice = bytes
                .get(off..off.saturating_add(4))
                .ok_or(AbiWireError::InvalidLength { len: bytes.len() })?;
            let arr: [u8; 4] = slice
                .try_into()
                .map_err(|_| AbiWireError::InvalidLength { len: bytes.len() })?;
            Ok(LittleEndian::from_bits(u32::from_ne_bytes(arr)).to_native())
        };
        let read_u64 = |off: usize| -> Result<u64, AbiWireError> {
            let slice = bytes
                .get(off..off.saturating_add(8))
                .ok_or(AbiWireError::InvalidLength { len: bytes.len() })?;
            let arr: [u8; 8] = slice
                .try_into()
                .map_err(|_| AbiWireError::InvalidLength { len: bytes.len() })?;
            Ok(LittleEndian::from_bits(u64::from_ne_bytes(arr)).to_native())
        };

        let first = *bytes
            .first()
            .ok_or(AbiWireError::InvalidLength { len: bytes.len() })?;

        match bytes.len() {
            1 => Ok((Self::new(Abi::from_wire(first)?, 0), None)),
            Self::WIRE_LEN => {
                let abi = Abi::from_wire(first)?;
                let brk = read_u64(1)?;
                Ok((Self::new(abi, brk), None))
            }
            len if len >= Self::EXTENDED_HEADER_LEN => {
                let abi = Abi::from_wire(first)?;
                let flag = *bytes
                    .get(1)
                    .ok_or(AbiWireError::InvalidLength { len: bytes.len() })?;
                if flag != ABI_CONFIG_V2_FLAG {
                    return Err(AbiWireError::InvalidFlag { raw: flag });
                }
                let umask = read_u32(4)? & 0o777;
                let initial_brk = read_u64(8)?;
                let decode_fd = |v: u64| (v != ABI_CONFIG_NONE_FD).then_some(v);
                let ns_fd = decode_fd(read_u64(16)?);
                let cwd_fd = decode_fd(read_u64(24)?);
                let proc_fd = decode_fd(read_u64(32)?);
                let cwd_tail = bytes.get(Self::EXTENDED_HEADER_LEN..).unwrap_or(&[]);
                let cwd = if cwd_tail.is_empty() {
                    None
                } else {
                    Some(core::str::from_utf8(cwd_tail).map_err(|_| AbiWireError::InvalidCwdUtf8)?)
                };
                Ok((
                    Self {
                        abi,
                        initial_brk,
                        umask,
                        ns_fd,
                        cwd_fd,
                        proc_fd,
                    },
                    cwd,
                ))
            }
            len => Err(AbiWireError::InvalidLength { len }),
        }
    }

    /// Decodes a 1-byte, 9-byte, or extended v2 payload written to
    /// `proc:<id>/abi`, ignoring any trailing CWD slice.
    ///
    /// # Errors
    ///
    /// Returns [`AbiWireError`] if decoding fails.
    pub fn from_wire(bytes: &[u8]) -> Result<Self, AbiWireError> {
        Self::from_wire_with_cwd(bytes).map(|(cfg, _)| cfg)
    }
}

/// Snapshot read from `proc:<id>/abi`, carrying the context's active [`Abi`]
/// and any Linux exit code or fatal termination signal recorded by the kernel.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AbiStatus {
    /// Active execution ABI personality.
    pub abi: Abi,
    /// Low 8-bit Linux exit code if the thread terminated normally via
    /// `exit(2)` / `exit_group(2)`.
    pub exit_status: Option<u8>,
    /// Fatal Linux signal number (`1..=64`) if the thread was terminated by
    /// an uncaught signal.
    pub exit_signal: Option<u8>,
}

impl AbiStatus {
    /// Size of the 3-byte wire representation read from `proc:<id>/abi`.
    pub const WIRE_LEN: usize = 3;

    /// Encodes `self` into `[abi, status_kind, value]` where `status_kind` is
    /// `0` (none), `1` (normal exit code), or `2` (fatal signal number).
    pub const fn to_wire(self) -> [u8; Self::WIRE_LEN] {
        if let Some(sig) = self.exit_signal {
            [self.abi.to_wire(), 2, sig]
        } else if let Some(code) = self.exit_status {
            [self.abi.to_wire(), 1, code]
        } else {
            [self.abi.to_wire(), 0, 0]
        }
    }

    /// Decodes a 3-byte snapshot read from `proc:<id>/abi`.
    ///
    /// # Errors
    ///
    /// Returns [`AbiWireError`] if the slice length is not `3`, the ABI byte
    /// is invalid, or the status kind byte is not `0`, `1`, or `2`.
    pub fn from_wire(bytes: &[u8]) -> Result<Self, AbiWireError> {
        let [tag, kind, value] = *bytes else {
            return Err(AbiWireError::InvalidLength { len: bytes.len() });
        };
        let abi = Abi::from_wire(tag)?;
        let (exit_status, exit_signal) = match kind {
            0 => (None, None),
            1 => (Some(value), None),
            2 => (None, Some(value)),
            raw => return Err(AbiWireError::InvalidFlag { raw }),
        };
        Ok(Self {
            abi,
            exit_status,
            exit_signal,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn abi_wire_round_trip_and_rejection() {
        assert_eq!(Abi::default(), Abi::Redox);
        assert_eq!(Abi::from_wire(Abi::Redox.to_wire()), Ok(Abi::Redox));
        assert_eq!(Abi::from_wire(Abi::Linux.to_wire()), Ok(Abi::Linux));
        assert_eq!(Abi::from_wire(2), Err(InvalidAbi { raw: 2 }));
        assert_eq!(Abi::from_wire(u8::MAX), Err(InvalidAbi { raw: u8::MAX }));

        let cfg = AbiConfig::new(Abi::Linux, 0x0040_5000);
        assert_eq!(AbiConfig::from_wire(&cfg.to_wire()), Ok(cfg));
        assert_eq!(
            AbiConfig::from_wire(&[Abi::Linux.to_wire()]),
            Ok(AbiConfig::new(Abi::Linux, 0))
        );
        assert!(AbiConfig::from_wire(&[1, 2]).is_err());

        let ext = AbiConfig {
            abi: Abi::Linux,
            initial_brk: 0x0080_0000,
            umask: 0o027,
            ns_fd: Some(0x8000_0001),
            cwd_fd: Some(0x8000_0002),
            proc_fd: Some(0x8000_0003),
        };
        let hdr = ext.to_extended_header();
        assert_eq!(AbiConfig::from_wire_with_cwd(&hdr), Ok((ext, None)));
        #[cfg(feature = "alloc")]
        {
            let full = ext.to_wire_extended(Some(b"/home/ferric"));
            assert_eq!(
                AbiConfig::from_wire_with_cwd(&full),
                Ok((ext, Some("/home/ferric")))
            );
        }

        let status = AbiStatus {
            abi: Abi::Linux,
            exit_status: Some(42),
            exit_signal: None,
        };
        assert_eq!(AbiStatus::from_wire(&status.to_wire()), Ok(status));
        let sig_status = AbiStatus {
            abi: Abi::Linux,
            exit_status: None,
            exit_signal: Some(12),
        };
        assert_eq!(AbiStatus::from_wire(&sig_status.to_wire()), Ok(sig_status));
        let none_status = AbiStatus {
            abi: Abi::Redox,
            exit_status: None,
            exit_signal: None,
        };
        assert_eq!(
            AbiStatus::from_wire(&none_status.to_wire()),
            Ok(none_status)
        );
    }
}
