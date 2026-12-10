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
    }
}
