//! Linux generic (`x86_64` and `aarch64`) error numbers and conversions from
//! Redox `syscall::error` numbers.
//!
//! Reference: Linux `errno(3)` and `syscall(2)` (negative return values in the
//! range `-4095..=-1`).

use core::fmt;

/// A positive Linux error number (negated on return from a Linux syscall).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(transparent)]
pub struct LinuxErrno(pub i32);

impl LinuxErrno {
    /// Operation not permitted.
    pub const EPERM: Self = Self(1);
    /// No such file or directory.
    pub const ENOENT: Self = Self(2);
    /// No such process.
    pub const ESRCH: Self = Self(3);
    /// Interrupted system call.
    pub const EINTR: Self = Self(4);
    /// I/O error.
    pub const EIO: Self = Self(5);
    /// No such device or address.
    pub const ENXIO: Self = Self(6);
    /// Argument list too long.
    pub const E2BIG: Self = Self(7);
    /// Exec format error.
    pub const ENOEXEC: Self = Self(8);
    /// Bad file descriptor.
    pub const EBADF: Self = Self(9);
    /// No child processes.
    pub const ECHILD: Self = Self(10);
    /// Resource temporarily unavailable (`EWOULDBLOCK` on Linux).
    pub const EAGAIN: Self = Self(11);
    /// Out of memory.
    pub const ENOMEM: Self = Self(12);
    /// Permission denied.
    pub const EACCES: Self = Self(13);
    /// Bad address.
    pub const EFAULT: Self = Self(14);
    /// Block device required.
    pub const ENOTBLK: Self = Self(15);
    /// Device or resource busy.
    pub const EBUSY: Self = Self(16);
    /// File exists.
    pub const EEXIST: Self = Self(17);
    /// Invalid cross-device link.
    pub const EXDEV: Self = Self(18);
    /// No such device.
    pub const ENODEV: Self = Self(19);
    /// Not a directory.
    pub const ENOTDIR: Self = Self(20);
    /// Is a directory.
    pub const EISDIR: Self = Self(21);
    /// Invalid argument.
    pub const EINVAL: Self = Self(22);
    /// File table overflow.
    pub const ENFILE: Self = Self(23);
    /// Too many open files.
    pub const EMFILE: Self = Self(24);
    /// Inappropriate ioctl for device.
    pub const ENOTTY: Self = Self(25);
    /// Text file busy.
    pub const ETXTBSY: Self = Self(26);
    /// File too large.
    pub const EFBIG: Self = Self(27);
    /// No space left on device.
    pub const ENOSPC: Self = Self(28);
    /// Illegal seek.
    pub const ESPIPE: Self = Self(29);
    /// Read-only file system.
    pub const EROFS: Self = Self(30);
    /// Too many links.
    pub const EMLINK: Self = Self(31);
    /// Broken pipe.
    pub const EPIPE: Self = Self(32);
    /// Numerical argument out of domain.
    pub const EDOM: Self = Self(33);
    /// Numerical result out of range.
    pub const ERANGE: Self = Self(34);
    /// Resource deadlock avoided (`EDEADLOCK` on Linux).
    pub const EDEADLK: Self = Self(35);
    /// File name too long.
    pub const ENAMETOOLONG: Self = Self(36);
    /// No locks available.
    pub const ENOLCK: Self = Self(37);
    /// Function not implemented.
    pub const ENOSYS: Self = Self(38);
    /// Directory not empty.
    pub const ENOTEMPTY: Self = Self(39);
    /// Too many levels of symbolic links.
    pub const ELOOP: Self = Self(40);
    /// Operation would block (alias for [`Self::EAGAIN`] on Linux).
    pub const EWOULDBLOCK: Self = Self::EAGAIN;
    /// Value too large for defined data type.
    pub const EOVERFLOW: Self = Self(75);
    /// Illegal byte sequence.
    pub const EILSEQ: Self = Self(84);
    /// Socket operation on non-socket.
    pub const ENOTSOCK: Self = Self(88);
    /// Message too long.
    pub const EMSGSIZE: Self = Self(90);
    /// Protocol not available.
    pub const ENOPROTOOPT: Self = Self(92);
    /// Protocol not supported.
    pub const EPROTONOSUPPORT: Self = Self(93);
    /// Socket type not supported.
    pub const ESOCKTNOSUPPORT: Self = Self(94);
    /// Operation not supported.
    pub const EOPNOTSUPP: Self = Self(95);
    /// Address family not supported by protocol.
    pub const EAFNOSUPPORT: Self = Self(97);
    /// Address already in use.
    pub const EADDRINUSE: Self = Self(98);
    /// Connection reset by peer.
    pub const ECONNRESET: Self = Self(104);
    /// Transport endpoint is not connected.
    pub const ENOTCONN: Self = Self(107);
    /// Connection timed out.
    pub const ETIMEDOUT: Self = Self(110);
    /// Connection refused.
    pub const ECONNREFUSED: Self = Self(111);
    /// Operation now in progress.
    pub const EINPROGRESS: Self = Self(115);

    /// Encodes the error as a negative Linux syscall return value (`-errno`).
    pub const fn to_syscall_ret(self) -> usize {
        self.0.wrapping_neg() as isize as usize
    }

    /// Translates a `redox_syscall` positive error number into the matching
    /// Linux error number.
    ///
    /// Redox numbers `1..=131` mostly align with Linux generic errnos, except
    /// Redox assigns distinct codes to `EWOULDBLOCK` (`41`, Linux `11`),
    /// `EDEADLOCK` (`58`, Linux `35`), and internal `ERSVD` (`132`).
    pub const fn from_redox_errno(redox_errno: i32) -> Self {
        match redox_errno {
            41 => Self::EAGAIN,
            58 => Self::EDEADLK,
            1..=131 => Self(redox_errno),
            _ => Self::EIO,
        }
    }

    /// Encodes a Linux syscall `Result<usize, LinuxErrno>` into the raw return
    /// register value (`rax` on `x86_64`, `x0` on `aarch64`).
    pub const fn encode_result(result: Result<usize, Self>) -> usize {
        match result {
            Ok(value) => value,
            Err(err) => err.to_syscall_ret(),
        }
    }
}

impl fmt::Display for LinuxErrno {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "LinuxErrno({})", self.0)
    }
}

impl core::error::Error for LinuxErrno {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn negative_return_encoding_matches_linux_convention() {
        assert_eq!(LinuxErrno::EPERM.to_syscall_ret(), (-1_isize) as usize);
        assert_eq!(LinuxErrno::ENOSYS.to_syscall_ret(), (-38_isize) as usize);
        assert_eq!(LinuxErrno::encode_result(Ok(42)), 42);
        assert_eq!(
            LinuxErrno::encode_result(Err(LinuxErrno::EINVAL)),
            (-22_isize) as usize
        );
    }

    #[test]
    fn redox_divergent_errnos_map_to_linux_values() {
        // Redox EWOULDBLOCK (41) -> Linux EAGAIN/EWOULDBLOCK (11)
        assert_eq!(LinuxErrno::from_redox_errno(41), LinuxErrno::EAGAIN);
        assert_eq!(LinuxErrno::EWOULDBLOCK, LinuxErrno::EAGAIN);
        // Redox EDEADLOCK (58) -> Linux EDEADLK (35)
        assert_eq!(LinuxErrno::from_redox_errno(58), LinuxErrno::EDEADLK);
        // Redox internal ERSVD (132) must not leak as Linux ERFKILL (132)
        assert_eq!(LinuxErrno::from_redox_errno(132), LinuxErrno::EIO);
        // Out-of-range values fall back safely to EIO
        assert_eq!(LinuxErrno::from_redox_errno(0), LinuxErrno::EIO);
        assert_eq!(LinuxErrno::from_redox_errno(-5), LinuxErrno::EIO);
        // Standard shared errnos pass through unchanged
        assert_eq!(LinuxErrno::from_redox_errno(2), LinuxErrno::ENOENT);
        assert_eq!(LinuxErrno::from_redox_errno(38), LinuxErrno::ENOSYS);
        assert_eq!(LinuxErrno::from_redox_errno(95), LinuxErrno::EOPNOTSUPP);
    }
}
