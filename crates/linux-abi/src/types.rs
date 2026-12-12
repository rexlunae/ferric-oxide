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
/// Do not follow symbolic links (`AT_SYMLINK_NOFOLLOW`).
pub const AT_SYMLINK_NOFOLLOW: u32 = 0x100;
/// Remove directory instead of unlinking file (`AT_REMOVEDIR`), or check
/// access using effective IDs (`AT_EACCESS`).
pub const AT_REMOVEDIR: u32 = 0x200;
/// Check access using effective IDs (`AT_EACCESS`).
pub const AT_EACCESS: u32 = 0x200;
/// Follow symbolic links (`AT_SYMLINK_FOLLOW`).
pub const AT_SYMLINK_FOLLOW: u32 = 0x400;
/// Operate on `dirfd` itself when `pathname` is empty (`AT_EMPTY_PATH`).
pub const AT_EMPTY_PATH: u32 = 0x1000;

/// Fail `renameat2(2)` with `EEXIST` if the destination exists (`RENAME_NOREPLACE`).
pub const RENAME_NOREPLACE: u32 = 1 << 0;
/// Atomically exchange source and destination (`RENAME_EXCHANGE`).
pub const RENAME_EXCHANGE: u32 = 1 << 1;

/// Permit `mremap(2)` to move the mapping to a new address (`MREMAP_MAYMOVE`).
pub const MREMAP_MAYMOVE: usize = 1;
/// Move the mapping to the exact address in `new_address` (`MREMAP_FIXED`).
pub const MREMAP_FIXED: usize = 2;
/// Do not unmap the old mapping (`MREMAP_DONTUNMAP`).
pub const MREMAP_DONTUNMAP: usize = 4;

/// `access(2)` / `faccessat(2)` existence test (`F_OK`).
pub const F_OK: u32 = 0;
/// `access(2)` / `faccessat(2)` execute permission test (`X_OK`).
pub const X_OK: u32 = 1;
/// `access(2)` / `faccessat(2)` write permission test (`W_OK`).
pub const W_OK: u32 = 2;
/// `access(2)` / `faccessat(2)` read permission test (`R_OK`).
pub const R_OK: u32 = 4;

/// `statx(2)` basic stats mask (`STATX_BASIC_STATS`).
pub const STATX_BASIC_STATS: u32 = 0x0000_07ff;

/// `clock_nanosleep(2)` flag requesting an absolute wakeup time (`TIMER_ABSTIME`).
pub const TIMER_ABSTIME: u32 = 1;

/// `utimensat(2)` sentinel setting a timestamp to the current time (`UTIME_NOW`).
pub const UTIME_NOW: i64 = (1 << 30) - 1;
/// `utimensat(2)` sentinel leaving a timestamp unchanged (`UTIME_OMIT`).
pub const UTIME_OMIT: i64 = (1 << 30) - 2;

/// `madvise(2)` advice values shared across `x86_64` and `aarch64`.
pub const MADV_NORMAL: i32 = 0;
/// `madvise(2)`: expect random page references (`MADV_RANDOM`).
pub const MADV_RANDOM: i32 = 1;
/// `madvise(2)`: expect sequential page references (`MADV_SEQUENTIAL`).
pub const MADV_SEQUENTIAL: i32 = 2;
/// `madvise(2)`: expect access in the near future (`MADV_WILLNEED`).
pub const MADV_WILLNEED: i32 = 3;
/// `madvise(2)`: pages are not needed (`MADV_DONTNEED`).
pub const MADV_DONTNEED: i32 = 4;
/// `madvise(2)`: pages may be lazily freed (`MADV_FREE`).
pub const MADV_FREE: i32 = 8;
/// `madvise(2)`: do not inherit across fork (`MADV_DONTFORK`).
pub const MADV_DONTFORK: i32 = 10;
/// `madvise(2)`: undo `MADV_DONTFORK` (`MADV_DOFORK`).
pub const MADV_DOFORK: i32 = 11;
/// `madvise(2)`: enable transparent huge pages (`MADV_HUGEPAGE`).
pub const MADV_HUGEPAGE: i32 = 14;
/// `madvise(2)`: disable transparent huge pages (`MADV_NOHUGEPAGE`).
pub const MADV_NOHUGEPAGE: i32 = 15;
/// `madvise(2)`: exclude from core dumps (`MADV_DONTDUMP`).
pub const MADV_DONTDUMP: i32 = 16;
/// `madvise(2)`: undo `MADV_DONTDUMP` (`MADV_DODUMP`).
pub const MADV_DODUMP: i32 = 17;

/// `msync(2)` asynchronous sync flag (`MS_ASYNC`).
pub const MS_ASYNC: i32 = 1;
/// `msync(2)` invalidate cached mappings (`MS_INVALIDATE`).
pub const MS_INVALIDATE: i32 = 2;
/// `msync(2)` synchronous flush flag (`MS_SYNC`).
pub const MS_SYNC: i32 = 4;

/// `getrusage(2)` selector: calling process (`RUSAGE_SELF`).
pub const RUSAGE_SELF: i32 = 0;
/// `getrusage(2)` selector: terminated children (`RUSAGE_CHILDREN`).
pub const RUSAGE_CHILDREN: i32 = -1;
/// `getrusage(2)` selector: calling thread (`RUSAGE_THREAD`).
pub const RUSAGE_THREAD: i32 = 1;

/// Size in bytes of Linux 64-bit `struct rusage` (`2 * timeval` + `14 * c_long`).
pub const RUSAGE_SIZE: usize = 144;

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

/// Linux `O_CREAT` flag bit (identical on `x86_64` and `aarch64`).
pub const O_CREAT: u32 = 0o000_0100;
/// Linux `O_EXCL` flag bit (identical on `x86_64` and `aarch64`).
pub const O_EXCL: u32 = 0o000_0200;
/// Linux `O_TRUNC` flag bit (identical on `x86_64` and `aarch64`).
pub const O_TRUNC: u32 = 0o000_1000;
/// Linux `O_APPEND` flag bit (identical on `x86_64` and `aarch64`).
pub const O_APPEND: u32 = 0o000_2000;
/// Linux `O_NONBLOCK` flag bit (identical on `x86_64` and `aarch64`).
pub const O_NONBLOCK: u32 = 0o000_4000;
/// Linux `O_DSYNC` flag bit (identical on `x86_64` and `aarch64`).
pub const O_DSYNC: u32 = 0o001_0000;
/// Linux `O_CLOEXEC` flag bit (identical on `x86_64` and `aarch64`).
pub const O_CLOEXEC: u32 = 0o200_0000;
/// Linux `O_SYNC` flag bit (identical on `x86_64` and `aarch64`).
pub const O_SYNC: u32 = 0o401_0000;
/// Linux `O_PATH` flag bit (identical on `x86_64` and `aarch64`).
pub const O_PATH: u32 = 0o1000_0000;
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

// Redox `syscall::flag::O_*` bit positions (for `openat` and `F_GETFL`/`F_SETFL` translation).
const REDOX_O_RDONLY: u32 = 0x0001_0000;
const REDOX_O_WRONLY: u32 = 0x0002_0000;
const REDOX_O_RDWR: u32 = 0x0003_0000;
const REDOX_O_ACCMODE: u32 = REDOX_O_RDONLY | REDOX_O_WRONLY | REDOX_O_RDWR;
const REDOX_O_NONBLOCK: u32 = 0x0004_0000;
const REDOX_O_APPEND: u32 = 0x0008_0000;
const REDOX_O_FSYNC: u32 = 0x0080_0000;
const REDOX_O_CREAT: u32 = 0x0200_0000;
const REDOX_O_TRUNC: u32 = 0x0400_0000;
const REDOX_O_EXCL: u32 = 0x0800_0000;
const REDOX_O_DIRECTORY: u32 = 0x1000_0000;
const REDOX_O_STAT: u32 = 0x2000_0000;
const REDOX_O_NOFOLLOW: u32 = 0x8000_0000;
const REDOX_O_FCNTL_MASK: u32 = REDOX_O_NONBLOCK | REDOX_O_APPEND | REDOX_O_FSYNC;

/// Result of translating Linux `open(2)`/`openat(2)` flags and mode into
/// Ferric/Redox scheme `kopenat` parameters.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LinuxOpenTranslation {
    /// Redox `O_*` open flags combined with the masked creation mode in bits `0..12`.
    pub redox_flags: usize,
    /// Redox `O_FCNTL_MASK` subset passed as `fcntl_flags`.
    pub redox_fcntl_flags: u32,
    /// Whether `FD_CLOEXEC` must be set on the installed descriptor.
    pub cloexec: bool,
    /// Whether `O_NOFOLLOW` was requested.
    pub nofollow: bool,
    /// Whether `O_DIRECTORY` was requested.
    pub directory: bool,
    /// Whether `O_PATH` was requested (opens a metadata-only handle).
    pub path_only: bool,
}

/// Translates Linux `openat(2)` `flags`, `mode`, and `umask` for `arch` into
/// Ferric/Redox `kopenat` flags.
pub const fn linux_open_flags_to_redox(
    arch: Arch,
    linux_flags: u32,
    mode: u32,
    umask: u32,
) -> LinuxOpenTranslation {
    let path_only = linux_flags & O_PATH != 0;
    let cloexec = linux_flags & O_CLOEXEC != 0;
    let directory = linux_flags & o_directory_bit(arch) != 0;
    let nofollow = linux_flags & o_nofollow_bit(arch) != 0;

    let mut redox = if path_only {
        REDOX_O_STAT
    } else {
        match linux_flags & O_ACCMODE {
            O_WRONLY => REDOX_O_WRONLY,
            O_RDWR => REDOX_O_RDWR,
            _ => REDOX_O_RDONLY,
        }
    };

    if !path_only {
        if linux_flags & O_NONBLOCK != 0 {
            redox |= REDOX_O_NONBLOCK;
        }
        if linux_flags & O_APPEND != 0 {
            redox |= REDOX_O_APPEND;
        }
        if linux_flags & (O_SYNC | O_DSYNC) != 0 {
            redox |= REDOX_O_FSYNC;
        }
        if linux_flags & O_CREAT != 0 {
            redox |= REDOX_O_CREAT;
            let masked_mode = (mode & 0o7777) & !(umask & 0o777);
            redox |= masked_mode;
        }
        if linux_flags & O_TRUNC != 0 {
            redox |= REDOX_O_TRUNC;
        }
        if linux_flags & O_EXCL != 0 {
            redox |= REDOX_O_EXCL;
        }
    }
    if directory {
        redox |= REDOX_O_DIRECTORY;
    }
    if nofollow {
        redox |= REDOX_O_NOFOLLOW;
    }

    LinuxOpenTranslation {
        redox_flags: redox as usize,
        redox_fcntl_flags: redox & REDOX_O_FCNTL_MASK,
        cloexec,
        nofollow,
        directory,
        path_only,
    }
}

/// Linux `struct statx_timestamp` (16 bytes).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(C)]
pub struct StatxTimestamp {
    /// Whole seconds since the Unix epoch.
    pub tv_sec: i64,
    /// Nanoseconds (`0..1_000_000_000`).
    pub tv_nsec: u32,
    /// Reserved padding.
    pub _reserved: i32,
}

const _: () = assert!(size_of::<StatxTimestamp>() == 16);

/// Linux `struct statx` (256 bytes, identical on `x86_64` and `aarch64`).
///
/// Reference: Linux `statx(2)` manual page.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(C)]
pub struct Statx {
    /// Mask of filled fields (`STATX_*`).
    pub stx_mask: u32,
    /// Preferred I/O block size.
    pub stx_blksize: u32,
    /// Extra file attribute indicators.
    pub stx_attributes: u64,
    /// Number of hard links.
    pub stx_nlink: u32,
    /// Owner user ID.
    pub stx_uid: u32,
    /// Owner group ID.
    pub stx_gid: u32,
    /// File type and mode.
    pub stx_mode: u16,
    /// Reserved padding.
    pub _spare0: [u16; 1],
    /// Inode number.
    pub stx_ino: u64,
    /// Total size in bytes.
    pub stx_size: u64,
    /// Number of 512-byte blocks allocated.
    pub stx_blocks: u64,
    /// Mask of supported `stx_attributes` bits.
    pub stx_attributes_mask: u64,
    /// Last access timestamp.
    pub stx_atime: StatxTimestamp,
    /// Creation (birth) timestamp.
    pub stx_btime: StatxTimestamp,
    /// Last status change timestamp.
    pub stx_ctime: StatxTimestamp,
    /// Last modification timestamp.
    pub stx_mtime: StatxTimestamp,
    /// Major device number (for device files).
    pub stx_rdev_major: u32,
    /// Minor device number (for device files).
    pub stx_rdev_minor: u32,
    /// Major device number of containing filesystem.
    pub stx_dev_major: u32,
    /// Minor device number of containing filesystem.
    pub stx_dev_minor: u32,
    /// Mount ID.
    pub stx_mnt_id: u64,
    /// Direct I/O memory alignment.
    pub stx_dio_mem_align: u32,
    /// Direct I/O offset alignment.
    pub stx_dio_offset_align: u32,
    /// Reserved trailing padding.
    pub _spare3: [u64; 12],
}

const _: () = assert!(size_of::<Statx>() == 256);

impl Statx {
    /// Serializes this `struct statx` into its exact 256-byte native-endian
    /// ABI layout without `unsafe`.
    pub fn to_bytes(&self) -> [u8; 256] {
        let mut out = [0u8; 256];
        let mut put = |off: usize, src: &[u8]| {
            if let Some(dst) = out.get_mut(off..off.saturating_add(src.len())) {
                dst.copy_from_slice(src);
            }
        };
        put(0, &self.stx_mask.to_ne_bytes());
        put(4, &self.stx_blksize.to_ne_bytes());
        put(8, &self.stx_attributes.to_ne_bytes());
        put(16, &self.stx_nlink.to_ne_bytes());
        put(20, &self.stx_uid.to_ne_bytes());
        put(24, &self.stx_gid.to_ne_bytes());
        put(28, &self.stx_mode.to_ne_bytes());
        put(32, &self.stx_ino.to_ne_bytes());
        put(40, &self.stx_size.to_ne_bytes());
        put(48, &self.stx_blocks.to_ne_bytes());
        put(56, &self.stx_attributes_mask.to_ne_bytes());
        put(64, &self.stx_atime.tv_sec.to_ne_bytes());
        put(72, &self.stx_atime.tv_nsec.to_ne_bytes());
        put(80, &self.stx_btime.tv_sec.to_ne_bytes());
        put(88, &self.stx_btime.tv_nsec.to_ne_bytes());
        put(96, &self.stx_ctime.tv_sec.to_ne_bytes());
        put(104, &self.stx_ctime.tv_nsec.to_ne_bytes());
        put(112, &self.stx_mtime.tv_sec.to_ne_bytes());
        put(120, &self.stx_mtime.tv_nsec.to_ne_bytes());
        put(128, &self.stx_rdev_major.to_ne_bytes());
        put(132, &self.stx_rdev_minor.to_ne_bytes());
        put(136, &self.stx_dev_major.to_ne_bytes());
        put(140, &self.stx_dev_minor.to_ne_bytes());
        put(144, &self.stx_mnt_id.to_ne_bytes());
        put(152, &self.stx_dio_mem_align.to_ne_bytes());
        put(156, &self.stx_dio_offset_align.to_ne_bytes());
        out
    }
}

/// Encodes one 8-byte-aligned Linux `struct linux_dirent64` entry into `out`.
///
/// Layout: `d_ino: u64` (0..8), `d_off: i64` (8..16), `d_reclen: u16` (16..18),
/// `d_type: u8` (18), `d_name: [u8]` + NUL + zero padding to an 8-byte boundary.
///
/// Returns `Some(reclen)` on success, or `None` if `out` is too small or
/// `name` is too long to represent in `u16`.
pub fn encode_linux_dirent64(
    ino: u64,
    off: i64,
    d_type: u8,
    name: &[u8],
    out: &mut [u8],
) -> Option<usize> {
    let raw_len = 19usize.checked_add(name.len())?.checked_add(1)?;
    let reclen = raw_len.checked_next_multiple_of(8)?;
    let reclen_u16 = u16::try_from(reclen).ok()?;
    let dst = out.get_mut(..reclen)?;
    dst.fill(0);
    dst.get_mut(0..8)?.copy_from_slice(&ino.to_ne_bytes());
    dst.get_mut(8..16)?.copy_from_slice(&off.to_ne_bytes());
    dst.get_mut(16..18)?
        .copy_from_slice(&reclen_u16.to_ne_bytes());
    *dst.get_mut(18)? = d_type;
    dst.get_mut(19..19usize.checked_add(name.len())?)?
        .copy_from_slice(name);
    Some(reclen)
}

/// Maps a POSIX/Redox `st_mode` file-type field (`st_mode & 0xF000`) to a
/// Linux `d_type` byte for `getdents64(2)`.
pub const fn mode_to_linux_d_type(mode: u16) -> u8 {
    match mode & 0xF000 {
        0x1000 => 1,  // DT_FIFO
        0x2000 => 2,  // DT_CHR
        0x4000 => 4,  // DT_DIR
        0x6000 => 6,  // DT_BLK
        0x8000 => 8,  // DT_REG
        0xA000 => 10, // DT_LNK
        0xC000 => 12, // DT_SOCK
        _ => 0,       // DT_UNKNOWN
    }
}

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

    #[test]
    fn open_flags_statx_and_dirent64_encode_cleanly() {
        let tr = linux_open_flags_to_redox(
            Arch::X86_64,
            O_RDWR | O_CREAT | O_TRUNC | O_CLOEXEC,
            0o666,
            0o022,
        );
        assert!(tr.cloexec);
        assert_eq!(tr.redox_flags & 0o777, 0o644);
        assert_ne!(tr.redox_flags & (REDOX_O_CREAT as usize), 0);
        assert_ne!(tr.redox_flags & (REDOX_O_TRUNC as usize), 0);

        let aarch_dir = linux_open_flags_to_redox(
            Arch::Aarch64,
            o_directory_bit(Arch::Aarch64) | o_nofollow_bit(Arch::Aarch64),
            0,
            0o022,
        );
        assert!(aarch_dir.directory);
        assert!(aarch_dir.nofollow);

        let stx = Statx {
            stx_mask: STATX_BASIC_STATS,
            stx_mode: 0o100_644,
            stx_size: 1234,
            ..Default::default()
        };
        assert_eq!(stx.to_bytes().len(), 256);

        let mut buf = [0u8; 64];
        let len = encode_linux_dirent64(42, 7, mode_to_linux_d_type(0x8000), b"hello", &mut buf)
            .expect("dirent fits");
        assert_eq!(len % 8, 0);
        assert_eq!(len, 32);
        assert_eq!(buf[18], 8);
        assert_eq!(&buf[19..25], b"hello\0");
        assert_eq!(
            encode_linux_dirent64(42, 7, 8, b"hello", &mut buf[..16]),
            None
        );
    }
}
