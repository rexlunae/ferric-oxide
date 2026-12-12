//! `sys/signalfd.h` implementation.
//!
//! Non-POSIX Linux interface, see <https://www.man7.org/linux/man-pages/man2/signalfd.2.html>.

#[cfg(target_os = "linux")]
use crate::{error::ResultExt, platform::Sys};
use crate::{
    header::{
        bits_sigset_t::sigset_t,
        fcntl::{O_CLOEXEC, O_NONBLOCK},
    },
    platform::types::c_int,
};

/// Set the close-on-exec (`FD_CLOEXEC`) flag on the new signalfd descriptor.
pub const SFD_CLOEXEC: c_int = O_CLOEXEC;
/// Set the `O_NONBLOCK` file status flag on the new signalfd descriptor.
pub const SFD_NONBLOCK: c_int = O_NONBLOCK;

/// 128-byte Linux `struct signalfd_siginfo` read from a `signalfd(2)` descriptor.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct signalfd_siginfo {
    /// Signal number.
    pub ssi_signo: u32,
    /// Error number (unused).
    pub ssi_errno: i32,
    /// Signal code.
    pub ssi_code: i32,
    /// PID of sender.
    pub ssi_pid: u32,
    /// Real UID of sender.
    pub ssi_uid: u32,
    /// File descriptor (`SIGIO`).
    pub ssi_fd: i32,
    /// Kernel timer ID (POSIX timers).
    pub ssi_tid: u32,
    /// Band event (`SIGIO`).
    pub ssi_band: u32,
    /// POSIX timer overrun count.
    pub ssi_overrun: u32,
    /// Trap number that caused signal.
    pub ssi_trapno: u32,
    /// Exit status or signal (`SIGCHLD`).
    pub ssi_status: i32,
    /// Integer sent by `sigqueue(3)`.
    pub ssi_int: i32,
    /// Pointer sent by `sigqueue(3)`.
    pub ssi_ptr: u64,
    /// User CPU time consumed (`SIGCHLD`).
    pub ssi_utime: u64,
    /// System CPU time consumed (`SIGCHLD`).
    pub ssi_stime: u64,
    /// Address that generated signal (hardware-generated signals).
    pub ssi_addr: u64,
    /// Least significant bit of address (`SIGBUS`).
    pub ssi_addr_lsb: u16,
    /// Padding.
    pub __pad2: u16,
    /// System call number (`SIGSYS`).
    pub ssi_syscall: i32,
    /// Address of system call instruction (`SIGSYS`).
    pub ssi_call_addr: u64,
    /// Architecture (`SIGSYS`).
    pub ssi_arch: u32,
    /// Reserved padding to 128 bytes.
    pub __pad: [u8; 28],
}

const _: () = assert!(core::mem::size_of::<signalfd_siginfo>() == 128);

/// See <https://www.man7.org/linux/man-pages/man2/signalfd.2.html>.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn signalfd(fd: c_int, mask: *const sigset_t, flags: c_int) -> c_int {
    #[cfg(target_os = "linux")]
    {
        unsafe { Sys::signalfd(fd, mask, flags) }.or_minus_one_errno()
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (fd, mask, flags);
        crate::platform::ERRNO.set(crate::header::errno::ENOSYS);
        -1
    }
}
