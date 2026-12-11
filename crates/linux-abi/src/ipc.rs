//! Clean-room Linux ABI event-loop, timer/signal/event/memfd, and Unix-domain
//! socket (`AF_UNIX` + `SCM_RIGHTS`) definitions for `x86_64` and `aarch64`.
//!
//! Derived from Linux `man-pages`: `epoll(7)`, `poll(2)`, `eventfd(2)`,
//! `timerfd_create(2)`, `signalfd(2)`, `memfd_create(2)`, `unix(7)`,
//! `sendmsg(2)`, `cmsg(3)`, and `socket(2)`.

use crate::arch::Arch;

fn get_u32(bytes: &[u8], off: usize) -> u32 {
    bytes
        .get(off..off.saturating_add(4))
        .and_then(|s| s.try_into().ok())
        .map_or(0, u32::from_ne_bytes)
}

fn get_i32(bytes: &[u8], off: usize) -> i32 {
    bytes
        .get(off..off.saturating_add(4))
        .and_then(|s| s.try_into().ok())
        .map_or(0, i32::from_ne_bytes)
}

fn get_i16(bytes: &[u8], off: usize) -> i16 {
    bytes
        .get(off..off.saturating_add(2))
        .and_then(|s| s.try_into().ok())
        .map_or(0, i16::from_ne_bytes)
}

fn get_u64(bytes: &[u8], off: usize) -> u64 {
    bytes
        .get(off..off.saturating_add(8))
        .and_then(|s| s.try_into().ok())
        .map_or(0, u64::from_ne_bytes)
}

fn get_i64(bytes: &[u8], off: usize) -> i64 {
    bytes
        .get(off..off.saturating_add(8))
        .and_then(|s| s.try_into().ok())
        .map_or(0, i64::from_ne_bytes)
}

fn put_bytes(dst: &mut [u8], off: usize, src: &[u8]) {
    if let Some(slot) = dst.get_mut(off..off.saturating_add(src.len())) {
        slot.copy_from_slice(src);
    }
}

/// `epoll(7)` control operations and event bitmasks.
pub mod epoll {
    /// Add a file descriptor to the epoll interest list (`EPOLL_CTL_ADD`).
    pub const EPOLL_CTL_ADD: i32 = 1;
    /// Remove a file descriptor from the epoll interest list (`EPOLL_CTL_DEL`).
    pub const EPOLL_CTL_DEL: i32 = 2;
    /// Modify the event mask of a registered descriptor (`EPOLL_CTL_MOD`).
    pub const EPOLL_CTL_MOD: i32 = 3;

    /// Close-on-exec flag for `epoll_create1(2)` (`EPOLL_CLOEXEC`).
    pub const EPOLL_CLOEXEC: u32 = 0o200_0000;

    /// Associated file is available for read operations (`EPOLLIN`).
    pub const EPOLLIN: u32 = 0x0001;
    /// Urgent data available for read (`EPOLLPRI`).
    pub const EPOLLPRI: u32 = 0x0002;
    /// Associated file is available for write operations (`EPOLLOUT`).
    pub const EPOLLOUT: u32 = 0x0004;
    /// Error condition on associated file descriptor (`EPOLLERR`).
    pub const EPOLLERR: u32 = 0x0008;
    /// Hang up on associated file descriptor (`EPOLLHUP`).
    pub const EPOLLHUP: u32 = 0x0010;
    /// Stream socket peer closed connection or shut down writing half (`EPOLLRDHUP`).
    pub const EPOLLRDHUP: u32 = 0x2000;
    /// One-shot behavior (`EPOLLONESHOT`).
    pub const EPOLLONESHOT: u32 = 1 << 30;
    /// Edge-triggered notification behavior (`EPOLLET`).
    pub const EPOLLET: u32 = 1 << 31;
}

/// Decoded `struct epoll_event`.
///
/// On `x86_64` Linux, `struct epoll_event` is packed to 12 bytes (`events` at
/// offset 0, `data` at offset 4). On `aarch64` Linux, it is naturally aligned
/// to 16 bytes (`events` at offset 0, 4-byte pad, `data` at offset 8).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct EpollEvent {
    /// Event bitmask (`EPOLLIN`, `EPOLLOUT`, `EPOLLHUP`, `EPOLLERR`, etc.).
    pub events: u32,
    /// Opaque 64-bit user data (`epoll_data_t`).
    pub data: u64,
}

impl EpollEvent {
    /// Wire size of `struct epoll_event` on `arch` (12 on `x86_64`, 16 on `aarch64`).
    #[must_use]
    pub const fn wire_size(arch: Arch) -> usize {
        match arch {
            Arch::X86_64 => 12,
            Arch::Aarch64 => 16,
        }
    }

    /// Decodes a `struct epoll_event` from its architecture-specific wire bytes.
    #[must_use]
    pub fn from_wire(arch: Arch, bytes: &[u8]) -> Option<Self> {
        let size = Self::wire_size(arch);
        if bytes.len() < size {
            return None;
        }
        let events = u32::from_ne_bytes(bytes.get(0..4)?.try_into().ok()?);
        let data_off: usize = match arch {
            Arch::X86_64 => 4,
            Arch::Aarch64 => 8,
        };
        let data = u64::from_ne_bytes(
            bytes
                .get(data_off..data_off.saturating_add(8))?
                .try_into()
                .ok()?,
        );
        Some(Self { events, data })
    }

    /// Serializes this event into `dst` (which must be at least
    /// [`Self::wire_size`] bytes). Returns the number of bytes written.
    pub fn write_wire(&self, arch: Arch, dst: &mut [u8]) -> Option<usize> {
        let size = Self::wire_size(arch);
        let slice = dst.get_mut(..size)?;
        slice.fill(0);
        slice
            .get_mut(0..4)?
            .copy_from_slice(&self.events.to_ne_bytes());
        let data_off: usize = match arch {
            Arch::X86_64 => 4,
            Arch::Aarch64 => 8,
        };
        slice
            .get_mut(data_off..data_off.saturating_add(8))?
            .copy_from_slice(&self.data.to_ne_bytes());
        Some(size)
    }
}

/// `poll(2)` / `ppoll(2)` event constants.
pub mod poll {
    /// Data available to read (`POLLIN`).
    pub const POLLIN: i16 = 0x0001;
    /// Urgent data available (`POLLPRI`).
    pub const POLLPRI: i16 = 0x0002;
    /// Writing will not block (`POLLOUT`).
    pub const POLLOUT: i16 = 0x0004;
    /// Error condition (`POLLERR`).
    pub const POLLERR: i16 = 0x0008;
    /// Hang up (`POLLHUP`).
    pub const POLLHUP: i16 = 0x0010;
    /// Invalid request: fd not open (`POLLNVAL`).
    pub const POLLNVAL: i16 = 0x0020;
    /// Peer closed writing half (`POLLRDHUP`).
    pub const POLLRDHUP: i16 = 0x2000;
}

/// Linux `struct pollfd` (8 bytes on both `x86_64` and `aarch64`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(C)]
pub struct PollFd {
    /// File descriptor to monitor (negative values are ignored).
    pub fd: i32,
    /// Requested event bitmask.
    pub events: i16,
    /// Returned event bitmask.
    pub revents: i16,
}

const _: () = assert!(core::mem::size_of::<PollFd>() == 8);

impl PollFd {
    /// Decodes a `struct pollfd` from 8 native-endian bytes.
    #[must_use]
    pub fn from_bytes(bytes: &[u8; 8]) -> Self {
        Self {
            fd: get_i32(bytes, 0),
            events: get_i16(bytes, 4),
            revents: get_i16(bytes, 6),
        }
    }

    /// Encodes this `struct pollfd` into 8 native-endian bytes.
    #[must_use]
    pub fn to_bytes(&self) -> [u8; 8] {
        let mut out = [0u8; 8];
        put_bytes(&mut out, 0, &self.fd.to_ne_bytes());
        put_bytes(&mut out, 4, &self.events.to_ne_bytes());
        put_bytes(&mut out, 6, &self.revents.to_ne_bytes());
        out
    }
}

/// `eventfd2(2)` flags.
pub mod eventfd {
    /// Semaphore-like read semantics (decrement by 1 instead of zeroing) (`EFD_SEMAPHORE`).
    pub const EFD_SEMAPHORE: u32 = 1;
    /// Non-blocking I/O (`EFD_NONBLOCK`).
    pub const EFD_NONBLOCK: u32 = 0o4000;
    /// Close-on-exec (`EFD_CLOEXEC`).
    pub const EFD_CLOEXEC: u32 = 0o200_0000;
}

/// `timerfd_create(2)` / `timerfd_settime(2)` flags.
pub mod timerfd {
    /// Non-blocking I/O (`TFD_NONBLOCK`).
    pub const TFD_NONBLOCK: u32 = 0o4000;
    /// Close-on-exec (`TFD_CLOEXEC`).
    pub const TFD_CLOEXEC: u32 = 0o200_0000;
    /// Interpret `it_value` as an absolute clock deadline (`TFD_TIMER_ABSTIME`).
    pub const TFD_TIMER_ABSTIME: u32 = 1;
    /// Cancel on clock set (`TFD_TIMER_CANCEL_ON_SET`).
    pub const TFD_TIMER_CANCEL_ON_SET: u32 = 2;
}

/// Linux `struct itimerspec` (32 bytes on both `x86_64` and `aarch64`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(C)]
pub struct ItimerSpec {
    /// Periodic interval seconds.
    pub it_interval_sec: i64,
    /// Periodic interval nanoseconds.
    pub it_interval_nsec: i64,
    /// Initial expiration seconds.
    pub it_value_sec: i64,
    /// Initial expiration nanoseconds.
    pub it_value_nsec: i64,
}

const _: () = assert!(core::mem::size_of::<ItimerSpec>() == 32);

impl ItimerSpec {
    /// Decodes a 32-byte `struct itimerspec`.
    #[must_use]
    pub fn from_bytes(bytes: &[u8; 32]) -> Self {
        Self {
            it_interval_sec: get_i64(bytes, 0),
            it_interval_nsec: get_i64(bytes, 8),
            it_value_sec: get_i64(bytes, 16),
            it_value_nsec: get_i64(bytes, 24),
        }
    }

    /// Serializes this `struct itimerspec` into 32 native-endian bytes.
    #[must_use]
    pub fn to_bytes(&self) -> [u8; 32] {
        let mut out = [0u8; 32];
        put_bytes(&mut out, 0, &self.it_interval_sec.to_ne_bytes());
        put_bytes(&mut out, 8, &self.it_interval_nsec.to_ne_bytes());
        put_bytes(&mut out, 16, &self.it_value_sec.to_ne_bytes());
        put_bytes(&mut out, 24, &self.it_value_nsec.to_ne_bytes());
        out
    }
}

/// `signalfd4(2)` flags and 128-byte `struct signalfd_siginfo`.
pub mod signalfd {
    /// Non-blocking I/O (`SFD_NONBLOCK`).
    pub const SFD_NONBLOCK: u32 = 0o4000;
    /// Close-on-exec (`SFD_CLOEXEC`).
    pub const SFD_CLOEXEC: u32 = 0o200_0000;
    /// Wire size of `struct signalfd_siginfo` (128 bytes on `x86_64` and `aarch64`).
    pub const SIGNALFD_SIGINFO_SIZE: usize = 128;

    /// Encodes a 128-byte Linux `struct signalfd_siginfo` for `(signo, pid, uid)`.
    #[must_use]
    pub fn encode_siginfo(signo: u32, pid: u32, uid: u32) -> [u8; SIGNALFD_SIGINFO_SIZE] {
        let mut out = [0u8; SIGNALFD_SIGINFO_SIZE];
        // `ssi_signo` at offset 0 (u32), `ssi_pid` at offset 12 (u32), `ssi_uid` at offset 16 (u32).
        super::put_bytes(&mut out, 0, &signo.to_ne_bytes());
        super::put_bytes(&mut out, 12, &pid.to_ne_bytes());
        super::put_bytes(&mut out, 16, &uid.to_ne_bytes());
        out
    }
}

/// `memfd_create(2)` and `fcntl(2)` file-sealing constants.
pub mod memfd {
    /// Set `FD_CLOEXEC` on the returned descriptor (`MFD_CLOEXEC`).
    pub const MFD_CLOEXEC: u32 = 0x0001;
    /// Permit sealing operations via `fcntl(F_ADD_SEALS)` (`MFD_ALLOW_SEALING`).
    pub const MFD_ALLOW_SEALING: u32 = 0x0002;
    /// Disable executable permissions on the memfd (`MFD_NOEXEC_SEAL`).
    pub const MFD_NOEXEC_SEAL: u32 = 0x0008;
    /// Allow executable permissions on the memfd (`MFD_EXEC`).
    pub const MFD_EXEC: u32 = 0x0010;

    /// `fcntl(2)` command to add seals (`F_ADD_SEALS`).
    pub const F_ADD_SEALS: i32 = 1033;
    /// `fcntl(2)` command to query seals (`F_GET_SEALS`).
    pub const F_GET_SEALS: i32 = 1034;

    /// Prevent further seals from being added (`F_SEAL_SEAL`).
    pub const F_SEAL_SEAL: u32 = 0x0001;
    /// Prevent file from shrinking (`F_SEAL_SHRINK`).
    pub const F_SEAL_SHRINK: u32 = 0x0002;
    /// Prevent file from growing (`F_SEAL_GROW`).
    pub const F_SEAL_GROW: u32 = 0x0004;
    /// Prevent writes (`F_SEAL_WRITE`).
    pub const F_SEAL_WRITE: u32 = 0x0008;
    /// Prevent future writable mappings (`F_SEAL_FUTURE_WRITE`).
    pub const F_SEAL_FUTURE_WRITE: u32 = 0x0010;
    /// Prevent execute permission changes (`F_SEAL_EXEC`).
    pub const F_SEAL_EXEC: u32 = 0x0020;
    /// Mask of all supported seal bits.
    pub const F_SEAL_ALL: u32 = F_SEAL_SEAL
        | F_SEAL_SHRINK
        | F_SEAL_GROW
        | F_SEAL_WRITE
        | F_SEAL_FUTURE_WRITE
        | F_SEAL_EXEC;
}

/// `socket(2)`, `AF_UNIX`, `sendmsg(2)`, and `SCM_RIGHTS` constants and codecs.
pub mod socket {
    /// Unix-domain address family (`AF_UNIX` / `AF_LOCAL`).
    pub const AF_UNIX: u16 = 1;

    /// Connection-oriented byte stream (`SOCK_STREAM`).
    pub const SOCK_STREAM: u32 = 1;
    /// Connectionless datagram (`SOCK_DGRAM`).
    pub const SOCK_DGRAM: u32 = 2;
    /// Connection-oriented sequenced packets (`SOCK_SEQPACKET`).
    pub const SOCK_SEQPACKET: u32 = 5;
    /// Mask of the base socket type bits.
    pub const SOCK_TYPE_MASK: u32 = 0x0f;
    /// Set `O_NONBLOCK` on the created socket (`SOCK_NONBLOCK`).
    pub const SOCK_NONBLOCK: u32 = 0o4000;
    /// Set `FD_CLOEXEC` on the created socket (`SOCK_CLOEXEC`).
    pub const SOCK_CLOEXEC: u32 = 0o200_0000;

    /// Socket-level option/cmsg namespace (`SOL_SOCKET`).
    pub const SOL_SOCKET: i32 = 1;
    /// Ancillary message type for passing open file descriptors (`SCM_RIGHTS`).
    pub const SCM_RIGHTS: i32 = 1;
    /// Ancillary message type for passing process credentials (`SCM_CREDENTIALS`).
    pub const SCM_CREDENTIALS: i32 = 2;

    /// Socket option: socket type (`SO_TYPE`).
    pub const SO_TYPE: i32 = 3;
    /// Socket option: pending socket error (`SO_ERROR`).
    pub const SO_ERROR: i32 = 4;
    /// Socket option: send buffer size (`SO_SNDBUF`).
    pub const SO_SNDBUF: i32 = 7;
    /// Socket option: receive buffer size (`SO_RCVBUF`).
    pub const SO_RCVBUF: i32 = 8;
    /// Socket option: pass credentials (`SO_PASSCRED`).
    pub const SO_PASSCRED: i32 = 16;
    /// Socket option: peer credentials `struct ucred` (`SO_PEERCRED`).
    pub const SO_PEERCRED: i32 = 17;
    /// Socket option: accepting connections (`SO_ACCEPTCONN`).
    pub const SO_ACCEPTCONN: i32 = 30;
    /// Socket option: address family (`SO_DOMAIN`).
    pub const SO_DOMAIN: i32 = 39;

    /// Shutdown reading half (`SHUT_RD`).
    pub const SHUT_RD: i32 = 0;
    /// Shutdown writing half (`SHUT_WR`).
    pub const SHUT_WR: i32 = 1;
    /// Shutdown both halves (`SHUT_RDWR`).
    pub const SHUT_RDWR: i32 = 2;

    /// Peek at incoming data without removing it (`MSG_PEEK`).
    pub const MSG_PEEK: u32 = 0x0002;
    /// Ancillary data was truncated (`MSG_CTRUNC`).
    pub const MSG_CTRUNC: u32 = 0x0008;
    /// Message payload was truncated (`MSG_TRUNC`).
    pub const MSG_TRUNC: u32 = 0x0020;
    /// Non-blocking send/receive (`MSG_DONTWAIT`).
    pub const MSG_DONTWAIT: u32 = 0x0040;
    /// Do not raise `SIGPIPE` on broken stream peer (`MSG_NOSIGNAL`).
    pub const MSG_NOSIGNAL: u32 = 0x4000;
    /// Set `FD_CLOEXEC` on file descriptors received via `SCM_RIGHTS` (`MSG_CMSG_CLOEXEC`).
    pub const MSG_CMSG_CLOEXEC: u32 = 0x4000_0000;

    /// Maximum `sun_path` length in `struct sockaddr_un` (108 bytes).
    pub const UNIX_PATH_MAX: usize = 108;
    /// Maximum number of file descriptors carried in one `SCM_RIGHTS` message (`SCM_MAX_FD`).
    pub const SCM_MAX_FD: usize = 253;

    /// Linux 64-bit `struct msghdr` (56 bytes on both `x86_64` and `aarch64`).
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub struct MsgHdr {
        /// Optional peer address pointer (`msg_name`).
        pub msg_name: usize,
        /// Peer address length (`msg_namelen`).
        pub msg_namelen: u32,
        /// Pointer to array of `struct iovec` (`msg_iov`).
        pub msg_iov: usize,
        /// Number of `iovec` elements (`msg_iovlen`).
        pub msg_iovlen: usize,
        /// Ancillary data buffer pointer (`msg_control`).
        pub msg_control: usize,
        /// Ancillary data buffer length (`msg_controllen`).
        pub msg_controllen: usize,
        /// Flags on received message (`msg_flags`).
        pub msg_flags: u32,
    }

    impl MsgHdr {
        /// Wire size of 64-bit `struct msghdr` (56 bytes).
        pub const WIRE_SIZE: usize = 56;

        /// Decodes a 56-byte 64-bit Linux `struct msghdr`.
        #[must_use]
        pub fn from_bytes(bytes: &[u8; Self::WIRE_SIZE]) -> Self {
            Self {
                msg_name: super::get_u64(bytes, 0) as usize,
                msg_namelen: super::get_u32(bytes, 8),
                msg_iov: super::get_u64(bytes, 16) as usize,
                msg_iovlen: super::get_u64(bytes, 24) as usize,
                msg_control: super::get_u64(bytes, 32) as usize,
                msg_controllen: super::get_u64(bytes, 40) as usize,
                msg_flags: super::get_u32(bytes, 48),
            }
        }

        /// Encodes this 64-bit `struct msghdr` into 56 native-endian bytes.
        #[must_use]
        pub fn to_bytes(&self) -> [u8; Self::WIRE_SIZE] {
            let mut out = [0u8; Self::WIRE_SIZE];
            super::put_bytes(&mut out, 0, &(self.msg_name as u64).to_ne_bytes());
            super::put_bytes(&mut out, 8, &self.msg_namelen.to_ne_bytes());
            super::put_bytes(&mut out, 16, &(self.msg_iov as u64).to_ne_bytes());
            super::put_bytes(&mut out, 24, &(self.msg_iovlen as u64).to_ne_bytes());
            super::put_bytes(&mut out, 32, &(self.msg_control as u64).to_ne_bytes());
            super::put_bytes(&mut out, 40, &(self.msg_controllen as u64).to_ne_bytes());
            super::put_bytes(&mut out, 48, &self.msg_flags.to_ne_bytes());
            out
        }
    }

    /// Linux 64-bit `struct cmsghdr` (16 bytes on both `x86_64` and `aarch64`).
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub struct CmsgHdr {
        /// Byte count including header (`cmsg_len`).
        pub cmsg_len: usize,
        /// Originating protocol (`cmsg_level`, e.g. `SOL_SOCKET`).
        pub cmsg_level: i32,
        /// Protocol-specific type (`cmsg_type`, e.g. `SCM_RIGHTS`).
        pub cmsg_type: i32,
    }

    impl CmsgHdr {
        /// Wire size of 64-bit `struct cmsghdr` (16 bytes).
        pub const WIRE_SIZE: usize = 16;

        /// Rounds `len` up to the 64-bit `CMSG_ALIGN` boundary (8 bytes).
        #[must_use]
        pub const fn align(len: usize) -> usize {
            len.saturating_add(7) & !7
        }

        /// Decodes a 16-byte 64-bit `struct cmsghdr`.
        #[must_use]
        pub fn from_bytes(bytes: &[u8; Self::WIRE_SIZE]) -> Self {
            Self {
                cmsg_len: super::get_u64(bytes, 0) as usize,
                cmsg_level: super::get_i32(bytes, 8),
                cmsg_type: super::get_i32(bytes, 12),
            }
        }

        /// Encodes this 16-byte 64-bit `struct cmsghdr`.
        #[must_use]
        pub fn to_bytes(&self) -> [u8; Self::WIRE_SIZE] {
            let mut out = [0u8; Self::WIRE_SIZE];
            super::put_bytes(&mut out, 0, &(self.cmsg_len as u64).to_ne_bytes());
            super::put_bytes(&mut out, 8, &self.cmsg_level.to_ne_bytes());
            super::put_bytes(&mut out, 12, &self.cmsg_type.to_ne_bytes());
            out
        }
    }

    /// Linux `struct ucred` returned by `getsockopt(SOL_SOCKET, SO_PEERCRED)` (12 bytes).
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub struct UCred {
        /// Peer process ID.
        pub pid: i32,
        /// Peer effective user ID.
        pub uid: u32,
        /// Peer effective group ID.
        pub gid: u32,
    }

    impl UCred {
        /// Encodes `struct ucred` into 12 native-endian bytes.
        #[must_use]
        pub fn to_bytes(&self) -> [u8; 12] {
            let mut out = [0u8; 12];
            super::put_bytes(&mut out, 0, &self.pid.to_ne_bytes());
            super::put_bytes(&mut out, 4, &self.uid.to_ne_bytes());
            super::put_bytes(&mut out, 8, &self.gid.to_ne_bytes());
            out
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn epoll_event_wire_layouts_match_x86_64_and_aarch64() {
        let ev = EpollEvent {
            events: epoll::EPOLLIN | epoll::EPOLLET,
            data: 0x0102_0304_0506_0708,
        };
        let mut x86_buf = [0u8; 16];
        assert_eq!(ev.write_wire(Arch::X86_64, &mut x86_buf), Some(12));
        assert_eq!(EpollEvent::from_wire(Arch::X86_64, &x86_buf), Some(ev));

        let mut arm_buf = [0u8; 16];
        assert_eq!(ev.write_wire(Arch::Aarch64, &mut arm_buf), Some(16));
        assert_eq!(&arm_buf[4..8], &[0, 0, 0, 0]);
        assert_eq!(EpollEvent::from_wire(Arch::Aarch64, &arm_buf), Some(ev));
    }

    #[test]
    fn pollfd_itimerspec_msghdr_and_cmsghdr_round_trip() {
        let pfd = PollFd {
            fd: 7,
            events: poll::POLLIN | poll::POLLOUT,
            revents: poll::POLLIN,
        };
        assert_eq!(PollFd::from_bytes(&pfd.to_bytes()), pfd);

        let its = ItimerSpec {
            it_interval_sec: 1,
            it_interval_nsec: 250_000_000,
            it_value_sec: 2,
            it_value_nsec: 500_000_000,
        };
        assert_eq!(ItimerSpec::from_bytes(&its.to_bytes()), its);

        let mh = socket::MsgHdr {
            msg_name: 0x1000,
            msg_namelen: 110,
            msg_iov: 0x2000,
            msg_iovlen: 2,
            msg_control: 0x3000,
            msg_controllen: 24,
            msg_flags: socket::MSG_CMSG_CLOEXEC,
        };
        assert_eq!(socket::MsgHdr::from_bytes(&mh.to_bytes()), mh);

        let cm = socket::CmsgHdr {
            cmsg_len: 20,
            cmsg_level: socket::SOL_SOCKET,
            cmsg_type: socket::SCM_RIGHTS,
        };
        assert_eq!(socket::CmsgHdr::from_bytes(&cm.to_bytes()), cm);
        assert_eq!(socket::CmsgHdr::align(20), 24);
    }
}
