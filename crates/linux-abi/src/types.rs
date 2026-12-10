//! Cross-architecture Linux ABI structures, flags, and constants shared across
//! `x86_64` and `aarch64`.
//!
//! Reference: Linux `man-pages` (`mmap(2)`, `futex(2)`, `clock_gettime(2)`,
//! `uname(2)`, `readv(2)`, `fcntl(2)`, `openat(2)`).

use core::mem::size_of;

use bitflags::bitflags;

use crate::arch::Arch;

/// Special `dirfd` sentinel meaning "current working directory" for `*at(2)`
/// syscalls (`openat`, `newfstatat`, `unlinkat`, etc.).
pub const AT_FDCWD: i32 = -100;

/// Maximum `iovec` entries accepted by `readv(2)` / `writev(2)` (`UIO_MAXIOV`).
pub const UIO_MAXIOV: usize = 1024;

/// Length of each NUL-terminated string field in Linux [`Utsname`].
pub const UTSNAME_FIELD_LEN: usize = 65;

/// Linux 64-bit `struct timespec` (16 bytes on both `x86_64` and `aarch64`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(C)]
pub struct Timespec {
    /// Whole seconds.
    pub tv_sec: i64,
    /// Nanoseconds (`0..1_000_000_000`).
    pub tv_nsec: i64,
}

const _: () = assert!(size_of::<Timespec>() == 16);

/// Linux `struct iovec` for `readv(2)` and `writev(2)`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(C)]
pub struct Iovec {
    /// Starting user-space address of the buffer.
    pub iov_base: usize,
    /// Number of bytes in the buffer.
    pub iov_len: usize,
}

/// Linux `struct new_utsname` (390 bytes) populated by `uname(2)`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(C)]
pub struct Utsname {
    /// Operating system name (e.g. `"Linux"`).
    pub sysname: [u8; UTSNAME_FIELD_LEN],
    /// Network node hostname.
    pub nodename: [u8; UTSNAME_FIELD_LEN],
    /// Operating system release (e.g. `"6.12.0-ferric"`).
    pub release: [u8; UTSNAME_FIELD_LEN],
    /// Operating system version string.
    pub version: [u8; UTSNAME_FIELD_LEN],
    /// Hardware architecture identifier (`"x86_64"` or `"aarch64"`).
    pub machine: [u8; UTSNAME_FIELD_LEN],
    /// NIS/YP domain name.
    pub domainname: [u8; UTSNAME_FIELD_LEN],
}

const _: () = assert!(size_of::<Utsname>() == 390);

impl Utsname {
    /// Builds the default Ferric Oxide Linux-ABI `utsname` for `arch`.
    ///
    /// Linux runtimes (`glibc` minimum-kernel check, Rust `std`, Wayland/Mesa)
    /// inspect `sysname == "Linux"` and parse `release` as `major.minor.patch`.
    pub fn ferric(arch: Arch) -> Self {
        let mut uts = Self {
            sysname: [0; UTSNAME_FIELD_LEN],
            nodename: [0; UTSNAME_FIELD_LEN],
            release: [0; UTSNAME_FIELD_LEN],
            version: [0; UTSNAME_FIELD_LEN],
            machine: [0; UTSNAME_FIELD_LEN],
            domainname: [0; UTSNAME_FIELD_LEN],
        };
        write_cstr(&mut uts.sysname, b"Linux");
        write_cstr(&mut uts.nodename, b"ferric");
        write_cstr(&mut uts.release, b"6.12.0-ferric");
        write_cstr(&mut uts.version, b"#1 SMP Ferric Oxide Linux ABI");
        write_cstr(&mut uts.machine, arch.uname_machine().as_bytes());
        write_cstr(&mut uts.domainname, b"(none)");
        uts
    }

    /// Returns the raw 390-byte representation of this structure for usercopy.
    pub fn to_bytes(&self) -> [u8; 390] {
        let mut out = [0u8; 390];
        let fields = [
            &self.sysname,
            &self.nodename,
            &self.release,
            &self.version,
            &self.machine,
            &self.domainname,
        ];
        for (i, field) in fields.iter().enumerate() {
            let start = i.saturating_mul(UTSNAME_FIELD_LEN);
            let end = start.saturating_add(UTSNAME_FIELD_LEN);
            if let Some(dst) = out.get_mut(start..end) {
                dst.copy_from_slice(*field);
            }
        }
        out
    }
}

fn write_cstr(dst: &mut [u8; UTSNAME_FIELD_LEN], src: &[u8]) {
    let max_len = UTSNAME_FIELD_LEN.saturating_sub(1);
    let len = src.len().min(max_len);
    if let (Some(d), Some(s)) = (dst.get_mut(..len), src.get(..len)) {
        d.copy_from_slice(s);
    }
    if let Some(nul) = dst.get_mut(len) {
        *nul = 0;
    }
}

/// Linux `clockid_t` values accepted by `clock_gettime(2)` and `clock_getres(2)`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(i32)]
pub enum ClockId {
    /// System-wide wall-clock time (`CLOCK_REALTIME`).
    Realtime = 0,
    /// Monotonic clock (`CLOCK_MONOTONIC`).
    Monotonic = 1,
    /// Monotonic raw hardware clock (`CLOCK_MONOTONIC_RAW`).
    MonotonicRaw = 4,
    /// Coarse wall-clock time (`CLOCK_REALTIME_COARSE`).
    RealtimeCoarse = 5,
    /// Coarse monotonic clock (`CLOCK_MONOTONIC_COARSE`).
    MonotonicCoarse = 6,
    /// Monotonic clock including suspend time (`CLOCK_BOOTTIME`).
    Boottime = 7,
}

impl ClockId {
    /// Decodes a raw Linux `clockid_t`.
    pub const fn from_raw(raw: i32) -> Option<Self> {
        match raw {
            0 => Some(Self::Realtime),
            1 => Some(Self::Monotonic),
            4 => Some(Self::MonotonicRaw),
            5 => Some(Self::RealtimeCoarse),
            6 => Some(Self::MonotonicCoarse),
            7 => Some(Self::Boottime),
            _ => None,
        }
    }
}

bitflags! {
    /// Protection flags for Linux `mmap(2)` and `mprotect(2)`.
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
    pub struct MmapProt: u32 {
        /// Pages may be read (`PROT_READ`).
        const READ = 0x1;
        /// Pages may be written (`PROT_WRITE`).
        const WRITE = 0x2;
        /// Pages may be executed (`PROT_EXEC`).
        const EXEC = 0x4;
    }

    /// Mapping flags for Linux `mmap(2)` (shared between `x86_64` and `aarch64`).
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
    pub struct MmapFlags: u32 {
        /// Share changes with other mappings of the object (`MAP_SHARED`).
        const SHARED = 0x01;
        /// Create a private copy-on-write mapping (`MAP_PRIVATE`).
        const PRIVATE = 0x02;
        /// Place the mapping at exactly `addr`, replacing overlapping mappings (`MAP_FIXED`).
        const FIXED = 0x10;
        /// Back the mapping with zeroed anonymous memory (`MAP_ANONYMOUS`).
        const ANONYMOUS = 0x20;
        /// Hint that the mapping grows downward (`MAP_STACK`).
        const STACK = 0x20000;
        /// Place the mapping at `addr` only if the range is free (`MAP_FIXED_NOREPLACE`).
        const FIXED_NOREPLACE = 0x10_0000;
    }
}

/// Mask of the command bits in a Linux `futex(2)` `futex_op` argument.
pub const FUTEX_CMD_MASK: u32 = !(FUTEX_PRIVATE_FLAG | FUTEX_CLOCK_REALTIME);
/// Linux `futex(2)` flag indicating a process-private futex (`FUTEX_PRIVATE_FLAG`).
pub const FUTEX_PRIVATE_FLAG: u32 = 128;
/// Linux `futex(2)` flag selecting `CLOCK_REALTIME` (`FUTEX_CLOCK_REALTIME`).
pub const FUTEX_CLOCK_REALTIME: u32 = 256;

/// Decoded Linux `futex(2)` command (after masking off flag bits).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(u32)]
pub enum FutexCmd {
    /// `FUTEX_WAIT`.
    Wait = 0,
    /// `FUTEX_WAKE`.
    Wake = 1,
    /// `FUTEX_REQUEUE`.
    Requeue = 3,
    /// `FUTEX_CMP_REQUEUE`.
    CmpRequeue = 4,
    /// `FUTEX_WAIT_BITSET`.
    WaitBitset = 9,
    /// `FUTEX_WAKE_BITSET`.
    WakeBitset = 10,
}

impl FutexCmd {
    /// Decodes the command bits from a raw `futex_op` argument.
    pub const fn from_raw_op(op: u32) -> Option<Self> {
        match op & FUTEX_CMD_MASK {
            0 => Some(Self::Wait),
            1 => Some(Self::Wake),
            3 => Some(Self::Requeue),
            4 => Some(Self::CmpRequeue),
            9 => Some(Self::WaitBitset),
            10 => Some(Self::WakeBitset),
            _ => None,
        }
    }
}

/// Linux `lseek(2)` `whence` values.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(usize)]
pub enum SeekWhence {
    /// Offset from start of file (`SEEK_SET`).
    Set = 0,
    /// Offset from current cursor (`SEEK_CUR`).
    Cur = 1,
    /// Offset from end of file (`SEEK_END`).
    End = 2,
}

impl SeekWhence {
    /// Decodes a raw `whence` argument.
    pub const fn from_raw(raw: usize) -> Option<Self> {
        match raw {
            0 => Some(Self::Set),
            1 => Some(Self::Cur),
            2 => Some(Self::End),
            _ => None,
        }
    }
}

/// Linux `fcntl(2)` command numbers (shared across `x86_64` and `aarch64`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(usize)]
pub enum FcntlCmd {
    /// `F_DUPFD`.
    DupFd = 0,
    /// `F_GETFD`.
    GetFd = 1,
    /// `F_SETFD`.
    SetFd = 2,
    /// `F_GETFL`.
    GetFl = 3,
    /// `F_SETFL`.
    SetFl = 4,
    /// `F_DUPFD_CLOEXEC`.
    DupFdCloexec = 1030,
}

impl FcntlCmd {
    /// Decodes a raw `fcntl(2)` command number.
    pub const fn from_raw(raw: usize) -> Option<Self> {
        match raw {
            0 => Some(Self::DupFd),
            1 => Some(Self::GetFd),
            2 => Some(Self::SetFd),
            3 => Some(Self::GetFl),
            4 => Some(Self::SetFl),
            1030 => Some(Self::DupFdCloexec),
            _ => None,
        }
    }
}

/// Linux `O_CLOEXEC` flag bit (identical on `x86_64` and `aarch64`).
pub const O_CLOEXEC: u32 = 0o200_0000;
/// Linux `O_APPEND` flag bit (identical on `x86_64` and `aarch64`).
pub const O_APPEND: u32 = 0o000_2000;
/// Linux `O_NONBLOCK` flag bit (identical on `x86_64` and `aarch64`).
pub const O_NONBLOCK: u32 = 0o000_4000;
/// Linux `O_ACCMODE` mask (`O_RDONLY = 0`, `O_WRONLY = 1`, `O_RDWR = 2`).
pub const O_ACCMODE: u32 = 0o3;
/// Linux `O_RDONLY`.
pub const O_RDONLY: u32 = 0;
/// Linux `O_WRONLY`.
pub const O_WRONLY: u32 = 1;
/// Linux `O_RDWR`.
pub const O_RDWR: u32 = 2;
/// Linux `FD_CLOEXEC` descriptor flag for `F_GETFD`/`F_SETFD`.
pub const FD_CLOEXEC: usize = 1;

// Redox `syscall::flag::O_*` bit positions (for `F_GETFL`/`F_SETFL` translation).
const REDOX_O_RDONLY: u32 = 0x0001_0000;
const REDOX_O_WRONLY: u32 = 0x0002_0000;
const REDOX_O_RDWR: u32 = 0x0003_0000;
const REDOX_O_ACCMODE: u32 = REDOX_O_RDONLY | REDOX_O_WRONLY | REDOX_O_RDWR;
const REDOX_O_NONBLOCK: u32 = 0x0004_0000;
const REDOX_O_APPEND: u32 = 0x0008_0000;

/// Translates Redox open/status flags (`O_RDONLY`/`O_WRONLY`/`O_RDWR`,
/// `O_NONBLOCK`, `O_APPEND`) into Linux `fcntl(F_GETFL)` flags.
pub const fn redox_status_flags_to_linux(redox_flags: u32) -> u32 {
    let mut out = match redox_flags & REDOX_O_ACCMODE {
        REDOX_O_WRONLY => O_WRONLY,
        REDOX_O_RDWR => O_RDWR,
        _ => O_RDONLY,
    };
    if redox_flags & REDOX_O_NONBLOCK != 0 {
        out |= O_NONBLOCK;
    }
    if redox_flags & REDOX_O_APPEND != 0 {
        out |= O_APPEND;
    }
    out
}

/// Applies Linux `fcntl(F_SETFL)` status flags (`O_NONBLOCK`, `O_APPEND`) onto
/// an existing Redox open-flags word, preserving access mode and other Redox
/// bits that `F_SETFL` must not alter.
pub const fn apply_linux_setfl_to_redox(current_redox: u32, linux_flags: u32) -> u32 {
    let mut updated = current_redox & !(REDOX_O_NONBLOCK | REDOX_O_APPEND);
    if linux_flags & O_NONBLOCK != 0 {
        updated |= REDOX_O_NONBLOCK;
    }
    if linux_flags & O_APPEND != 0 {
        updated |= REDOX_O_APPEND;
    }
    updated
}

/// Architecture-aware `O_DIRECTORY` bit (`x86_64` and `aarch64` differ!).
///
/// On `x86_64`, `O_DIRECTORY` is `0o020_0000`; on `aarch64`, it is `0o004_0000`.
pub const fn o_directory_bit(arch: Arch) -> u32 {
    match arch {
        Arch::X86_64 => 0o020_0000,
        Arch::Aarch64 => 0o004_0000,
    }
}

/// Architecture-aware `O_NOFOLLOW` bit (`x86_64` and `aarch64` differ!).
///
/// On `x86_64`, `O_NOFOLLOW` is `0o040_0000`; on `aarch64`, it is `0o010_0000`.
pub const fn o_nofollow_bit(arch: Arch) -> u32 {
    match arch {
        Arch::X86_64 => 0o040_0000,
        Arch::Aarch64 => 0o010_0000,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn utsname_encodes_architecture_and_nul_terminates() {
        let x = Utsname::ferric(Arch::X86_64);
        assert!(x.sysname.starts_with(b"Linux\0"));
        assert!(x.machine.starts_with(b"x86_64\0"));
        assert_eq!(x.to_bytes().len(), 390);

        let a = Utsname::ferric(Arch::Aarch64);
        assert!(a.sysname.starts_with(b"Linux\0"));
        assert!(a.machine.starts_with(b"aarch64\0"));
    }

    #[test]
    fn arch_specific_open_bits_match_linux_abi() {
        assert_eq!(o_directory_bit(Arch::X86_64), 0o020_0000);
        assert_eq!(o_directory_bit(Arch::Aarch64), 0o004_0000);
        assert_eq!(o_nofollow_bit(Arch::X86_64), 0o040_0000);
        assert_eq!(o_nofollow_bit(Arch::Aarch64), 0o010_0000);
    }

    #[test]
    fn futex_and_clock_decoders_handle_flags() {
        assert_eq!(
            FutexCmd::from_raw_op(FUTEX_PRIVATE_FLAG),
            Some(FutexCmd::Wait)
        );
        assert_eq!(
            FutexCmd::from_raw_op(1 | FUTEX_PRIVATE_FLAG),
            Some(FutexCmd::Wake)
        );
        assert_eq!(FutexCmd::from_raw_op(99), None);
        assert_eq!(ClockId::from_raw(0), Some(ClockId::Realtime));
        assert_eq!(ClockId::from_raw(1), Some(ClockId::Monotonic));
        assert_eq!(ClockId::from_raw(99), None);
    }

    #[test]
    fn fcntl_status_flags_translate_between_redox_and_linux() {
        let base = REDOX_O_RDWR;
        assert_eq!(redox_status_flags_to_linux(base), O_RDWR);

        let with_nb = apply_linux_setfl_to_redox(base, O_NONBLOCK | O_APPEND);
        assert_eq!(with_nb, REDOX_O_RDWR | REDOX_O_NONBLOCK | REDOX_O_APPEND);
        assert_eq!(
            redox_status_flags_to_linux(with_nb),
            O_RDWR | O_NONBLOCK | O_APPEND
        );

        // Clearing O_NONBLOCK keeps O_RDWR and O_APPEND intact.
        let cleared = apply_linux_setfl_to_redox(with_nb, O_APPEND);
        assert_eq!(cleared, REDOX_O_RDWR | REDOX_O_APPEND);
        assert_eq!(redox_status_flags_to_linux(cleared), O_RDWR | O_APPEND);

        // F_SETFL must ignore access mode bits in the Linux argument.
        let kept_mode = apply_linux_setfl_to_redox(REDOX_O_RDONLY, O_RDWR | O_NONBLOCK);
        assert_eq!(kept_mode, REDOX_O_RDONLY | REDOX_O_NONBLOCK);
        assert_eq!(
            redox_status_flags_to_linux(kept_mode),
            O_RDONLY | O_NONBLOCK
        );
    }
}
