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
pub mod elf;
pub mod errno;
pub mod fs;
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
/// personality and optional initial Linux `brk(2)` program break.
///
/// Accepts either a 1-byte payload (`[abi]`, `initial_brk = 0`) or a 9-byte
/// payload (`[abi, initial_brk_le_u64]`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AbiConfig {
    /// Target execution ABI personality.
    pub abi: Abi,
    /// Initial `brk(2)` address (page-aligned end of the executable's highest
    /// `PT_LOAD` segment, or `0` to allocate lazily).
    pub initial_brk: u64,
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
    /// Status flag byte was neither `0` nor `1`.
    #[error("invalid exit-status presence byte {raw}")]
    InvalidFlag {
        /// The unrecognized flag byte.
        raw: u8,
    },
}

impl AbiConfig {
    /// Size of the full 9-byte wire representation.
    pub const WIRE_LEN: usize = 9;

    /// Constructs a new ABI configuration.
    pub const fn new(abi: Abi, initial_brk: u64) -> Self {
        Self { abi, initial_brk }
    }

    /// Encodes `self` into a 9-byte little-endian payload for `proc:<id>/abi`.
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

    /// Decodes a 1-byte or 9-byte payload written to `proc:<id>/abi`.
    ///
    /// # Errors
    ///
    /// Returns [`AbiWireError`] if the slice length is neither `1` nor `9`, or
    /// the ABI tag byte is unrecognized.
    pub fn from_wire(bytes: &[u8]) -> Result<Self, AbiWireError> {
        match bytes {
            [tag] => Ok(Self {
                abi: Abi::from_wire(*tag)?,
                initial_brk: 0,
            }),
            [tag, b0, b1, b2, b3, b4, b5, b6, b7] => Ok(Self {
                abi: Abi::from_wire(*tag)?,
                initial_brk: u64::from_le_bytes([*b0, *b1, *b2, *b3, *b4, *b5, *b6, *b7]),
            }),
            _ => Err(AbiWireError::InvalidLength { len: bytes.len() }),
        }
    }
}

/// Snapshot read from `proc:<id>/abi`, carrying the context's active [`Abi`]
/// and any low 8-bit Linux exit status recorded by `exit(2)` / `exit_group(2)`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AbiStatus {
    /// Active execution ABI personality.
    pub abi: Abi,
    /// Low 8-bit Linux exit code if the thread terminated via Linux `exit` /
    /// `exit_group`.
    pub exit_status: Option<u8>,
}

impl AbiStatus {
    /// Size of the 3-byte wire representation read from `proc:<id>/abi`.
    pub const WIRE_LEN: usize = 3;

    /// Encodes `self` into `[abi, has_exit_status, exit_code]`.
    pub const fn to_wire(self) -> [u8; Self::WIRE_LEN] {
        match self.exit_status {
            Some(code) => [self.abi.to_wire(), 1, code],
            None => [self.abi.to_wire(), 0, 0],
        }
    }

    /// Decodes a 3-byte snapshot read from `proc:<id>/abi`.
    ///
    /// # Errors
    ///
    /// Returns [`AbiWireError`] if the slice length is not `3`, the ABI byte
    /// is invalid, or the presence flag is neither `0` nor `1`.
    pub fn from_wire(bytes: &[u8]) -> Result<Self, AbiWireError> {
        let [tag, has_exit, code] = *bytes else {
            return Err(AbiWireError::InvalidLength { len: bytes.len() });
        };
        let abi = Abi::from_wire(tag)?;
        let exit_status = match has_exit {
            0 => None,
            1 => Some(code),
            raw => return Err(AbiWireError::InvalidFlag { raw }),
        };
        Ok(Self { abi, exit_status })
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

        let status = AbiStatus {
            abi: Abi::Linux,
            exit_status: Some(42),
        };
        assert_eq!(AbiStatus::from_wire(&status.to_wire()), Ok(status));
        let none_status = AbiStatus {
            abi: Abi::Redox,
            exit_status: None,
        };
        assert_eq!(
            AbiStatus::from_wire(&none_status.to_wire()),
            Ok(none_status)
        );
    }
}
