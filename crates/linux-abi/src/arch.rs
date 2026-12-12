//! Architecture-specific Linux syscall tables and ABI layouts for `x86_64` and
//! `aarch64`.
//!
//! Reference: Linux `syscall(2)` and `syscalls(2)` manual pages, System V AMD64
//! ABI, and AAPCS64 (asm-generic syscall numbering).

use core::mem::{offset_of, size_of};

/// Supported Linux target architectures for Ferric Oxide's Tier 1 Linux ABI.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Arch {
    /// 64-bit x86 (`x86_64-unknown-linux-*`).
    X86_64,
    /// 64-bit ARM (`aarch64-unknown-linux-*`).
    Aarch64,
}

impl Arch {
    /// The architecture currently being compiled, when it is a Tier 1 Linux ABI
    /// target.
    #[cfg(target_arch = "x86_64")]
    pub const CURRENT: Option<Self> = Some(Self::X86_64);
    /// The architecture currently being compiled, when it is a Tier 1 Linux ABI
    /// target.
    #[cfg(target_arch = "aarch64")]
    pub const CURRENT: Option<Self> = Some(Self::Aarch64);
    /// The architecture currently being compiled, when it is not a Tier 1 Linux
    /// ABI target.
    #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
    pub const CURRENT: Option<Self> = None;

    /// The `uname(2)` `machine` string for this architecture.
    pub const fn uname_machine(self) -> &'static str {
        match self {
            Self::X86_64 => "x86_64",
            Self::Aarch64 => "aarch64",
        }
    }

    /// ELF64 `e_machine` constant for this architecture.
    pub const fn elf_machine(self) -> u16 {
        match self {
            Self::X86_64 => 62,   // EM_X86_64
            Self::Aarch64 => 183, // EM_AARCH64
        }
    }
}

/// Linux `x86_64` ABI definitions.
pub mod x86_64 {
    use super::{offset_of, size_of};

    /// Linux `x86_64` syscall numbers (`rax`).
    pub mod nr {
        /// `read(2)`.
        pub const READ: usize = 0;
        /// `write(2)`.
        pub const WRITE: usize = 1;
        /// `open(2)`.
        pub const OPEN: usize = 2;
        /// `close(2)`.
        pub const CLOSE: usize = 3;
        /// `stat(2)`.
        pub const STAT: usize = 4;
        /// `fstat(2)`.
        pub const FSTAT: usize = 5;
        /// `lstat(2)`.
        pub const LSTAT: usize = 6;
        /// `poll(2)`.
        pub const POLL: usize = 7;
        /// `lseek(2)`.
        pub const LSEEK: usize = 8;
        /// `mmap(2)`.
        pub const MMAP: usize = 9;
        /// `mprotect(2)`.
        pub const MPROTECT: usize = 10;
        /// `munmap(2)`.
        pub const MUNMAP: usize = 11;
        /// `brk(2)`.
        pub const BRK: usize = 12;
        /// `rt_sigaction(2)`.
        pub const RT_SIGACTION: usize = 13;
        /// `rt_sigprocmask(2)`.
        pub const RT_SIGPROCMASK: usize = 14;
        /// `rt_sigreturn(2)`.
        pub const RT_SIGRETURN: usize = 15;
        /// `ioctl(2)`.
        pub const IOCTL: usize = 16;
        /// `pread64(2)`.
        pub const PREAD64: usize = 17;
        /// `pwrite64(2)`.
        pub const PWRITE64: usize = 18;
        /// `readv(2)`.
        pub const READV: usize = 19;
        /// `writev(2)`.
        pub const WRITEV: usize = 20;
        /// `access(2)`.
        pub const ACCESS: usize = 21;
        /// `pipe(2)`.
        pub const PIPE: usize = 22;
        /// `sched_yield(2)`.
        pub const SCHED_YIELD: usize = 24;
        /// `mremap(2)`.
        pub const MREMAP: usize = 25;
        /// `msync(2)`.
        pub const MSYNC: usize = 26;
        /// `madvise(2)`.
        pub const MADVISE: usize = 28;
        /// `dup(2)`.
        pub const DUP: usize = 32;
        /// `dup2(2)`.
        pub const DUP2: usize = 33;
        /// `nanosleep(2)`.
        pub const NANOSLEEP: usize = 35;
        /// `getpid(2)`.
        pub const GETPID: usize = 39;
        /// `socket(2)`.
        pub const SOCKET: usize = 41;
        /// `connect(2)`.
        pub const CONNECT: usize = 42;
        /// `accept(2)`.
        pub const ACCEPT: usize = 43;
        /// `sendto(2)`.
        pub const SENDTO: usize = 44;
        /// `recvfrom(2)`.
        pub const RECVFROM: usize = 45;
        /// `sendmsg(2)`.
        pub const SENDMSG: usize = 46;
        /// `recvmsg(2)`.
        pub const RECVMSG: usize = 47;
        /// `shutdown(2)`.
        pub const SHUTDOWN: usize = 48;
        /// `bind(2)`.
        pub const BIND: usize = 49;
        /// `listen(2)`.
        pub const LISTEN: usize = 50;
        /// `getsockname(2)`.
        pub const GETSOCKNAME: usize = 51;
        /// `getpeername(2)`.
        pub const GETPEERNAME: usize = 52;
        /// `socketpair(2)`.
        pub const SOCKETPAIR: usize = 53;
        /// `setsockopt(2)`.
        pub const SETSOCKOPT: usize = 54;
        /// `getsockopt(2)`.
        pub const GETSOCKOPT: usize = 55;
        /// `clone(2)`.
        pub const CLONE: usize = 56;
        /// `fork(2)`.
        pub const FORK: usize = 57;
        /// `vfork(2)`.
        pub const VFORK: usize = 58;
        /// `execve(2)`.
        pub const EXECVE: usize = 59;
        /// `_exit(2)`.
        pub const EXIT: usize = 60;
        /// `wait4(2)`.
        pub const WAIT4: usize = 61;
        /// `kill(2)`.
        pub const KILL: usize = 62;
        /// `uname(2)`.
        pub const UNAME: usize = 63;
        /// `fcntl(2)`.
        pub const FCNTL: usize = 72;
        /// `flock(2)`.
        pub const FLOCK: usize = 73;
        /// `fsync(2)`.
        pub const FSYNC: usize = 74;
        /// `fdatasync(2)`.
        pub const FDATASYNC: usize = 75;
        /// `truncate(2)`.
        pub const TRUNCATE: usize = 76;
        /// `ftruncate(2)`.
        pub const FTRUNCATE: usize = 77;
        /// `getcwd(2)`.
        pub const GETCWD: usize = 79;
        /// `chdir(2)`.
        pub const CHDIR: usize = 80;
        /// `fchdir(2)`.
        pub const FCHDIR: usize = 81;
        /// `rename(2)`.
        pub const RENAME: usize = 82;
        /// `mkdir(2)`.
        pub const MKDIR: usize = 83;
        /// `rmdir(2)`.
        pub const RMDIR: usize = 84;
        /// `link(2)`.
        pub const LINK: usize = 86;
        /// `unlink(2)`.
        pub const UNLINK: usize = 87;
        /// `symlink(2)`.
        pub const SYMLINK: usize = 88;
        /// `readlink(2)`.
        pub const READLINK: usize = 89;
        /// `chmod(2)`.
        pub const CHMOD: usize = 90;
        /// `fchmod(2)`.
        pub const FCHMOD: usize = 91;
        /// `chown(2)`.
        pub const CHOWN: usize = 92;
        /// `fchown(2)`.
        pub const FCHOWN: usize = 93;
        /// `lchown(2)`.
        pub const LCHOWN: usize = 94;
        /// `umask(2)`.
        pub const UMASK: usize = 95;
        /// `gettimeofday(2)`.
        pub const GETTIMEOFDAY: usize = 96;
        /// `getrlimit(2)`.
        pub const GETRLIMIT: usize = 97;
        /// `getrusage(2)`.
        pub const GETRUSAGE: usize = 98;
        /// `getuid(2)`.
        pub const GETUID: usize = 102;
        /// `getgid(2)`.
        pub const GETGID: usize = 104;
        /// `geteuid(2)`.
        pub const GETEUID: usize = 107;
        /// `getegid(2)`.
        pub const GETEGID: usize = 108;
        /// `setpgid(2)`.
        pub const SETPGID: usize = 109;
        /// `getppid(2)`.
        pub const GETPPID: usize = 110;
        /// `getpgrp(2)`.
        pub const GETPGRP: usize = 111;
        /// `setsid(2)`.
        pub const SETSID: usize = 112;
        /// `getgroups(2)`.
        pub const GETGROUPS: usize = 115;
        /// `setresuid(2)`.
        pub const SETRESUID: usize = 117;
        /// `getresuid(2)`.
        pub const GETRESUID: usize = 118;
        /// `setresgid(2)`.
        pub const SETRESGID: usize = 119;
        /// `getresgid(2)`.
        pub const GETRESGID: usize = 120;
        /// `getpgid(2)`.
        pub const GETPGID: usize = 121;
        /// `getsid(2)`.
        pub const GETSID: usize = 124;
        /// `rt_sigpending(2)`.
        pub const RT_SIGPENDING: usize = 127;
        /// `sigaltstack(2)`.
        pub const SIGALTSTACK: usize = 131;
        /// `statfs(2)`.
        pub const STATFS: usize = 137;
        /// `fstatfs(2)`.
        pub const FSTATFS: usize = 138;
        /// `prctl(2)`.
        pub const PRCTL: usize = 157;
        /// `arch_prctl(2)`.
        pub const ARCH_PRCTL: usize = 158;
        /// `setrlimit(2)`.
        pub const SETRLIMIT: usize = 160;
        /// `chroot(2)`.
        pub const CHROOT: usize = 161;
        /// `gettid(2)`.
        pub const GETTID: usize = 186;
        /// `tkill(2)`.
        pub const TKILL: usize = 200;
        /// `futex(2)`.
        pub const FUTEX: usize = 202;
        /// `sched_setaffinity(2)`.
        pub const SCHED_SETAFFINITY: usize = 203;
        /// `sched_getaffinity(2)`.
        pub const SCHED_GETAFFINITY: usize = 204;
        /// `epoll_create(2)` (legacy).
        pub const EPOLL_CREATE: usize = 213;
        /// `getdents64(2)`.
        pub const GETDENTS64: usize = 217;
        /// `set_tid_address(2)`.
        pub const SET_TID_ADDRESS: usize = 218;
        /// `clock_gettime(2)`.
        pub const CLOCK_GETTIME: usize = 228;
        /// `clock_getres(2)`.
        pub const CLOCK_GETRES: usize = 229;
        /// `clock_nanosleep(2)`.
        pub const CLOCK_NANOSLEEP: usize = 230;
        /// `exit_group(2)`.
        pub const EXIT_GROUP: usize = 231;
        /// `epoll_wait(2)`.
        pub const EPOLL_WAIT: usize = 232;
        /// `epoll_ctl(2)`.
        pub const EPOLL_CTL: usize = 233;
        /// `tgkill(2)`.
        pub const TGKILL: usize = 234;
        /// `waitid(2)`.
        pub const WAITID: usize = 247;
        /// `openat(2)`.
        pub const OPENAT: usize = 257;
        /// `mkdirat(2)`.
        pub const MKDIRAT: usize = 258;
        /// `fchownat(2)`.
        pub const FCHOWNAT: usize = 260;
        /// `newfstatat(2)`.
        pub const NEWFSTATAT: usize = 262;
        /// `unlinkat(2)`.
        pub const UNLINKAT: usize = 263;
        /// `renameat(2)`.
        pub const RENAMEAT: usize = 264;
        /// `linkat(2)`.
        pub const LINKAT: usize = 265;
        /// `symlinkat(2)`.
        pub const SYMLINKAT: usize = 266;
        /// `readlinkat(2)`.
        pub const READLINKAT: usize = 267;
        /// `fchmodat(2)`.
        pub const FCHMODAT: usize = 268;
        /// `faccessat(2)`.
        pub const FACCESSAT: usize = 269;
        /// `ppoll(2)`.
        pub const PPOLL: usize = 271;
        /// `set_robust_list(2)`.
        pub const SET_ROBUST_LIST: usize = 273;
        /// `get_robust_list(2)`.
        pub const GET_ROBUST_LIST: usize = 274;
        /// `utimensat(2)`.
        pub const UTIMENSAT: usize = 280;
        /// `epoll_pwait(2)`.
        pub const EPOLL_PWAIT: usize = 281;
        /// `signalfd(2)` (legacy).
        pub const SIGNALFD: usize = 282;
        /// `timerfd_create(2)`.
        pub const TIMERFD_CREATE: usize = 283;
        /// `eventfd(2)` (legacy).
        pub const EVENTFD: usize = 284;
        /// `timerfd_settime(2)`.
        pub const TIMERFD_SETTIME: usize = 286;
        /// `timerfd_gettime(2)`.
        pub const TIMERFD_GETTIME: usize = 287;
        /// `accept4(2)`.
        pub const ACCEPT4: usize = 288;
        /// `signalfd4(2)`.
        pub const SIGNALFD4: usize = 289;
        /// `eventfd2(2)`.
        pub const EVENTFD2: usize = 290;
        /// `epoll_create1(2)`.
        pub const EPOLL_CREATE1: usize = 291;
        /// `dup3(2)`.
        pub const DUP3: usize = 292;
        /// `pipe2(2)`.
        pub const PIPE2: usize = 293;
        /// `prlimit64(2)`.
        pub const PRLIMIT64: usize = 302;
        /// `renameat2(2)`.
        pub const RENAMEAT2: usize = 316;
        /// `getrandom(2)`.
        pub const GETRANDOM: usize = 318;
        /// `memfd_create(2)`.
        pub const MEMFD_CREATE: usize = 319;
        /// `execveat(2)`.
        pub const EXECVEAT: usize = 322;
        /// `statx(2)`.
        pub const STATX: usize = 332;
        /// `clone3(2)`.
        pub const CLONE3: usize = 435;
        /// `faccessat2(2)`.
        pub const FACCESSAT2: usize = 439;
    }

    /// `arch_prctl(2)` sub-operation codes on `x86_64`.
    #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
    #[repr(usize)]
    pub enum ArchPrctlOp {
        /// Set the 64-bit base for the `GS` register (`ARCH_SET_GS`).
        SetGs = 0x1001,
        /// Set the 64-bit base for the `FS` register (`ARCH_SET_FS`).
        SetFs = 0x1002,
        /// Read the 64-bit base for the `FS` register (`ARCH_GET_FS`).
        GetFs = 0x1003,
        /// Read the 64-bit base for the `GS` register (`ARCH_GET_GS`).
        GetGs = 0x1004,
    }

    impl ArchPrctlOp {
        /// Decodes a raw `arch_prctl(2)` code.
        pub const fn from_raw(raw: usize) -> Option<Self> {
            match raw {
                0x1001 => Some(Self::SetGs),
                0x1002 => Some(Self::SetFs),
                0x1003 => Some(Self::GetFs),
                0x1004 => Some(Self::GetGs),
                _ => None,
            }
        }
    }

    /// Linux `x86_64` `struct stat` (144 bytes).
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    #[repr(C)]
    pub struct Stat {
        /// ID of device containing file.
        pub st_dev: u64,
        /// Inode number.
        pub st_ino: u64,
        /// Number of hard links.
        pub st_nlink: u64,
        /// File type and mode.
        pub st_mode: u32,
        /// User ID of owner.
        pub st_uid: u32,
        /// Group ID of owner.
        pub st_gid: u32,
        /// ABI padding.
        pub _pad0: u32,
        /// Device ID (if special file).
        pub st_rdev: u64,
        /// Total size in bytes.
        pub st_size: i64,
        /// Preferred I/O block size.
        pub st_blksize: i64,
        /// Number of 512-byte blocks allocated.
        pub st_blocks: i64,
        /// Time of last access (seconds).
        pub st_atime: i64,
        /// Time of last access (nanoseconds).
        pub st_atime_nsec: i64,
        /// Time of last modification (seconds).
        pub st_mtime: i64,
        /// Time of last modification (nanoseconds).
        pub st_mtime_nsec: i64,
        /// Time of last status change (seconds).
        pub st_ctime: i64,
        /// Time of last status change (nanoseconds).
        pub st_ctime_nsec: i64,
        /// Reserved ABI padding.
        pub _unused: [i64; 3],
    }

    const _: () = assert!(size_of::<Stat>() == 144);
    const _: () = assert!(offset_of!(Stat, st_nlink) == 16);
    const _: () = assert!(offset_of!(Stat, st_mode) == 24);
    const _: () = assert!(offset_of!(Stat, st_rdev) == 40);
    const _: () = assert!(offset_of!(Stat, st_size) == 48);
    const _: () = assert!(offset_of!(Stat, st_atime) == 72);

    impl Stat {
        /// Serializes this `x86_64` `struct stat` into its exact 144-byte
        /// native-endian ABI layout without `unsafe`.
        pub fn to_bytes(&self) -> [u8; 144] {
            let mut out = [0u8; 144];
            let mut put = |off: usize, src: &[u8]| {
                if let Some(dst) = out.get_mut(off..off.saturating_add(src.len())) {
                    dst.copy_from_slice(src);
                }
            };
            put(0, &self.st_dev.to_ne_bytes());
            put(8, &self.st_ino.to_ne_bytes());
            put(16, &self.st_nlink.to_ne_bytes());
            put(24, &self.st_mode.to_ne_bytes());
            put(28, &self.st_uid.to_ne_bytes());
            put(32, &self.st_gid.to_ne_bytes());
            put(36, &self._pad0.to_ne_bytes());
            put(40, &self.st_rdev.to_ne_bytes());
            put(48, &self.st_size.to_ne_bytes());
            put(56, &self.st_blksize.to_ne_bytes());
            put(64, &self.st_blocks.to_ne_bytes());
            put(72, &self.st_atime.to_ne_bytes());
            put(80, &self.st_atime_nsec.to_ne_bytes());
            put(88, &self.st_mtime.to_ne_bytes());
            put(96, &self.st_mtime_nsec.to_ne_bytes());
            put(104, &self.st_ctime.to_ne_bytes());
            put(112, &self.st_ctime_nsec.to_ne_bytes());
            out
        }
    }
}

/// Linux `aarch64` (asm-generic) ABI definitions.
pub mod aarch64 {
    use super::{offset_of, size_of};

    /// Linux `aarch64` syscall numbers (`x8`).
    pub mod nr {
        /// `getcwd(2)`.
        pub const GETCWD: usize = 17;
        /// `eventfd2(2)`.
        pub const EVENTFD2: usize = 19;
        /// `epoll_create1(2)`.
        pub const EPOLL_CREATE1: usize = 20;
        /// `epoll_ctl(2)`.
        pub const EPOLL_CTL: usize = 21;
        /// `epoll_pwait(2)`.
        pub const EPOLL_PWAIT: usize = 22;
        /// `dup(2)`.
        pub const DUP: usize = 23;
        /// `dup3(2)`.
        pub const DUP3: usize = 24;
        /// `fcntl(2)`.
        pub const FCNTL: usize = 25;
        /// `ioctl(2)`.
        pub const IOCTL: usize = 29;
        /// `flock(2)`.
        pub const FLOCK: usize = 32;
        /// `mkdirat(2)`.
        pub const MKDIRAT: usize = 34;
        /// `unlinkat(2)`.
        pub const UNLINKAT: usize = 35;
        /// `symlinkat(2)`.
        pub const SYMLINKAT: usize = 36;
        /// `linkat(2)`.
        pub const LINKAT: usize = 37;
        /// `renameat(2)`.
        pub const RENAMEAT: usize = 38;
        /// `statfs(2)`.
        pub const STATFS: usize = 43;
        /// `fstatfs(2)`.
        pub const FSTATFS: usize = 44;
        /// `truncate(2)`.
        pub const TRUNCATE: usize = 45;
        /// `ftruncate(2)`.
        pub const FTRUNCATE: usize = 46;
        /// `faccessat(2)`.
        pub const FACCESSAT: usize = 48;
        /// `chdir(2)`.
        pub const CHDIR: usize = 49;
        /// `fchdir(2)`.
        pub const FCHDIR: usize = 50;
        /// `chroot(2)`.
        pub const CHROOT: usize = 51;
        /// `fchmod(2)`.
        pub const FCHMOD: usize = 52;
        /// `fchmodat(2)`.
        pub const FCHMODAT: usize = 53;
        /// `fchownat(2)`.
        pub const FCHOWNAT: usize = 54;
        /// `fchown(2)`.
        pub const FCHOWN: usize = 55;
        /// `openat(2)`.
        pub const OPENAT: usize = 56;
        /// `close(2)`.
        pub const CLOSE: usize = 57;
        /// `pipe2(2)`.
        pub const PIPE2: usize = 59;
        /// `getdents64(2)`.
        pub const GETDENTS64: usize = 61;
        /// `lseek(2)`.
        pub const LSEEK: usize = 62;
        /// `read(2)`.
        pub const READ: usize = 63;
        /// `write(2)`.
        pub const WRITE: usize = 64;
        /// `readv(2)`.
        pub const READV: usize = 65;
        /// `writev(2)`.
        pub const WRITEV: usize = 66;
        /// `pread64(2)`.
        pub const PREAD64: usize = 67;
        /// `pwrite64(2)`.
        pub const PWRITE64: usize = 68;
        /// `ppoll(2)`.
        pub const PPOLL: usize = 73;
        /// `signalfd4(2)`.
        pub const SIGNALFD4: usize = 74;
        /// `readlinkat(2)`.
        pub const READLINKAT: usize = 78;
        /// `newfstatat(2)`.
        pub const NEWFSTATAT: usize = 79;
        /// `fstat(2)`.
        pub const FSTAT: usize = 80;
        /// `fsync(2)`.
        pub const FSYNC: usize = 82;
        /// `fdatasync(2)`.
        pub const FDATASYNC: usize = 83;
        /// `timerfd_create(2)`.
        pub const TIMERFD_CREATE: usize = 85;
        /// `timerfd_settime(2)`.
        pub const TIMERFD_SETTIME: usize = 86;
        /// `timerfd_gettime(2)`.
        pub const TIMERFD_GETTIME: usize = 87;
        /// `utimensat(2)`.
        pub const UTIMENSAT: usize = 88;
        /// `_exit(2)`.
        pub const EXIT: usize = 93;
        /// `exit_group(2)`.
        pub const EXIT_GROUP: usize = 94;
        /// `waitid(2)`.
        pub const WAITID: usize = 95;
        /// `set_tid_address(2)`.
        pub const SET_TID_ADDRESS: usize = 96;
        /// `futex(2)`.
        pub const FUTEX: usize = 98;
        /// `set_robust_list(2)`.
        pub const SET_ROBUST_LIST: usize = 99;
        /// `get_robust_list(2)`.
        pub const GET_ROBUST_LIST: usize = 100;
        /// `nanosleep(2)`.
        pub const NANOSLEEP: usize = 101;
        /// `clock_gettime(2)`.
        pub const CLOCK_GETTIME: usize = 113;
        /// `clock_getres(2)`.
        pub const CLOCK_GETRES: usize = 114;
        /// `clock_nanosleep(2)`.
        pub const CLOCK_NANOSLEEP: usize = 115;
        /// `sched_setaffinity(2)`.
        pub const SCHED_SETAFFINITY: usize = 122;
        /// `sched_getaffinity(2)`.
        pub const SCHED_GETAFFINITY: usize = 123;
        /// `sched_yield(2)`.
        pub const SCHED_YIELD: usize = 124;
        /// `kill(2)`.
        pub const KILL: usize = 129;
        /// `tkill(2)`.
        pub const TKILL: usize = 130;
        /// `tgkill(2)`.
        pub const TGKILL: usize = 131;
        /// `sigaltstack(2)`.
        pub const SIGALTSTACK: usize = 132;
        /// `rt_sigaction(2)`.
        pub const RT_SIGACTION: usize = 134;
        /// `rt_sigprocmask(2)`.
        pub const RT_SIGPROCMASK: usize = 135;
        /// `rt_sigpending(2)`.
        pub const RT_SIGPENDING: usize = 136;
        /// `rt_sigreturn(2)`.
        pub const RT_SIGRETURN: usize = 139;
        /// `setresuid(2)`.
        pub const SETRESUID: usize = 147;
        /// `getresuid(2)`.
        pub const GETRESUID: usize = 148;
        /// `setresgid(2)`.
        pub const SETRESGID: usize = 149;
        /// `getresgid(2)`.
        pub const GETRESGID: usize = 150;
        /// `setpgid(2)`.
        pub const SETPGID: usize = 154;
        /// `getpgid(2)`.
        pub const GETPGID: usize = 155;
        /// `getsid(2)`.
        pub const GETSID: usize = 156;
        /// `setsid(2)`.
        pub const SETSID: usize = 157;
        /// `getgroups(2)`.
        pub const GETGROUPS: usize = 158;
        /// `uname(2)`.
        pub const UNAME: usize = 160;
        /// `getrusage(2)`.
        pub const GETRUSAGE: usize = 165;
        /// `umask(2)`.
        pub const UMASK: usize = 166;
        /// `prctl(2)`.
        pub const PRCTL: usize = 167;
        /// `gettimeofday(2)`.
        pub const GETTIMEOFDAY: usize = 169;
        /// `getpid(2)`.
        pub const GETPID: usize = 172;
        /// `getppid(2)`.
        pub const GETPPID: usize = 173;
        /// `getuid(2)`.
        pub const GETUID: usize = 174;
        /// `geteuid(2)`.
        pub const GETEUID: usize = 175;
        /// `getgid(2)`.
        pub const GETGID: usize = 176;
        /// `getegid(2)`.
        pub const GETEGID: usize = 177;
        /// `gettid(2)`.
        pub const GETTID: usize = 178;
        /// `socket(2)`.
        pub const SOCKET: usize = 198;
        /// `socketpair(2)`.
        pub const SOCKETPAIR: usize = 199;
        /// `bind(2)`.
        pub const BIND: usize = 200;
        /// `listen(2)`.
        pub const LISTEN: usize = 201;
        /// `accept(2)`.
        pub const ACCEPT: usize = 202;
        /// `connect(2)`.
        pub const CONNECT: usize = 203;
        /// `getsockname(2)`.
        pub const GETSOCKNAME: usize = 204;
        /// `getpeername(2)`.
        pub const GETPEERNAME: usize = 205;
        /// `sendto(2)`.
        pub const SENDTO: usize = 206;
        /// `recvfrom(2)`.
        pub const RECVFROM: usize = 207;
        /// `setsockopt(2)`.
        pub const SETSOCKOPT: usize = 208;
        /// `getsockopt(2)`.
        pub const GETSOCKOPT: usize = 209;
        /// `shutdown(2)`.
        pub const SHUTDOWN: usize = 210;
        /// `sendmsg(2)`.
        pub const SENDMSG: usize = 211;
        /// `recvmsg(2)`.
        pub const RECVMSG: usize = 212;
        /// `brk(2)`.
        pub const BRK: usize = 214;
        /// `munmap(2)`.
        pub const MUNMAP: usize = 215;
        /// `mremap(2)`.
        pub const MREMAP: usize = 216;
        /// `clone(2)`.
        pub const CLONE: usize = 220;
        /// `execve(2)`.
        pub const EXECVE: usize = 221;
        /// `mmap(2)`.
        pub const MMAP: usize = 222;
        /// `mprotect(2)`.
        pub const MPROTECT: usize = 226;
        /// `msync(2)`.
        pub const MSYNC: usize = 227;
        /// `madvise(2)`.
        pub const MADVISE: usize = 233;
        /// `accept4(2)`.
        pub const ACCEPT4: usize = 242;
        /// `wait4(2)`.
        pub const WAIT4: usize = 260;
        /// `prlimit64(2)`.
        pub const PRLIMIT64: usize = 261;
        /// `renameat2(2)`.
        pub const RENAMEAT2: usize = 276;
        /// `getrandom(2)`.
        pub const GETRANDOM: usize = 278;
        /// `memfd_create(2)`.
        pub const MEMFD_CREATE: usize = 279;
        /// `execveat(2)`.
        pub const EXECVEAT: usize = 281;
        /// `statx(2)`.
        pub const STATX: usize = 291;
        /// `clone3(2)`.
        pub const CLONE3: usize = 435;
        /// `faccessat2(2)`.
        pub const FACCESSAT2: usize = 439;
    }

    /// Linux `aarch64` (asm-generic 64-bit) `struct stat` (128 bytes).
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    #[repr(C)]
    pub struct Stat {
        /// ID of device containing file.
        pub st_dev: u64,
        /// Inode number.
        pub st_ino: u64,
        /// File type and mode.
        pub st_mode: u32,
        /// Number of hard links.
        pub st_nlink: u32,
        /// User ID of owner.
        pub st_uid: u32,
        /// Group ID of owner.
        pub st_gid: u32,
        /// Device ID (if special file).
        pub st_rdev: u64,
        /// ABI padding.
        pub _pad1: u64,
        /// Total size in bytes.
        pub st_size: i64,
        /// Preferred I/O block size.
        pub st_blksize: i32,
        /// ABI padding.
        pub _pad2: i32,
        /// Number of 512-byte blocks allocated.
        pub st_blocks: i64,
        /// Time of last access (seconds).
        pub st_atime: i64,
        /// Time of last access (nanoseconds).
        pub st_atime_nsec: i64,
        /// Time of last modification (seconds).
        pub st_mtime: i64,
        /// Time of last modification (nanoseconds).
        pub st_mtime_nsec: i64,
        /// Time of last status change (seconds).
        pub st_ctime: i64,
        /// Time of last status change (nanoseconds).
        pub st_ctime_nsec: i64,
        /// Reserved ABI padding.
        pub _unused: [i32; 2],
    }

    const _: () = assert!(size_of::<Stat>() == 128);
    const _: () = assert!(offset_of!(Stat, st_mode) == 16);
    const _: () = assert!(offset_of!(Stat, st_nlink) == 20);
    const _: () = assert!(offset_of!(Stat, st_rdev) == 32);
    const _: () = assert!(offset_of!(Stat, st_size) == 48);
    const _: () = assert!(offset_of!(Stat, st_atime) == 72);

    impl Stat {
        /// Serializes this `aarch64` `struct stat` into its exact 128-byte
        /// native-endian ABI layout without `unsafe`.
        pub fn to_bytes(&self) -> [u8; 128] {
            let mut out = [0u8; 128];
            let mut put = |off: usize, src: &[u8]| {
                if let Some(dst) = out.get_mut(off..off.saturating_add(src.len())) {
                    dst.copy_from_slice(src);
                }
            };
            put(0, &self.st_dev.to_ne_bytes());
            put(8, &self.st_ino.to_ne_bytes());
            put(16, &self.st_mode.to_ne_bytes());
            put(20, &self.st_nlink.to_ne_bytes());
            put(24, &self.st_uid.to_ne_bytes());
            put(28, &self.st_gid.to_ne_bytes());
            put(32, &self.st_rdev.to_ne_bytes());
            put(40, &self._pad1.to_ne_bytes());
            put(48, &self.st_size.to_ne_bytes());
            put(56, &self.st_blksize.to_ne_bytes());
            put(60, &self._pad2.to_ne_bytes());
            put(64, &self.st_blocks.to_ne_bytes());
            put(72, &self.st_atime.to_ne_bytes());
            put(80, &self.st_atime_nsec.to_ne_bytes());
            put(88, &self.st_mtime.to_ne_bytes());
            put(96, &self.st_mtime_nsec.to_ne_bytes());
            put(104, &self.st_ctime.to_ne_bytes());
            put(112, &self.st_ctime_nsec.to_ne_bytes());
            out
        }
    }
}

/// Architecture-independent representation of a decoded Linux system call.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum LinuxSyscall {
    /// `read(2)`.
    Read,
    /// `write(2)`.
    Write,
    /// `open(2)` (`x86_64` legacy).
    Open,
    /// `openat(2)`.
    OpenAt,
    /// `close(2)`.
    Close,
    /// `stat(2)` (`x86_64` legacy).
    Stat,
    /// `fstat(2)`.
    Fstat,
    /// `lstat(2)` (`x86_64` legacy).
    Lstat,
    /// `newfstatat(2)`.
    NewFstatAt,
    /// `statx(2)`.
    Statx,
    /// `statfs(2)`.
    Statfs,
    /// `fstatfs(2)`.
    Fstatfs,
    /// `chroot(2)`.
    Chroot,
    /// `poll(2)` (`x86_64` legacy).
    Poll,
    /// `ppoll(2)`.
    Ppoll,
    /// `lseek(2)`.
    Lseek,
    /// `mmap(2)`.
    Mmap,
    /// `mprotect(2)`.
    Mprotect,
    /// `munmap(2)`.
    Munmap,
    /// `brk(2)`.
    Brk,
    /// `mremap(2)`.
    Mremap,
    /// `msync(2)`.
    Msync,
    /// `madvise(2)`.
    Madvise,
    /// `rt_sigaction(2)`.
    RtSigaction,
    /// `rt_sigprocmask(2)`.
    RtSigprocmask,
    /// `rt_sigreturn(2)`.
    RtSigreturn,
    /// `ioctl(2)`.
    Ioctl,
    /// `pread64(2)`.
    Pread64,
    /// `pwrite64(2)`.
    Pwrite64,
    /// `readv(2)`.
    Readv,
    /// `writev(2)`.
    Writev,
    /// `access(2)` (`x86_64` legacy).
    Access,
    /// `faccessat(2)`.
    FaccessAt,
    /// `faccessat2(2)`.
    FaccessAt2,
    /// `pipe(2)` (`x86_64` legacy).
    Pipe,
    /// `pipe2(2)`.
    Pipe2,
    /// `sched_yield(2)`.
    SchedYield,
    /// `sched_getaffinity(2)`.
    SchedGetaffinity,
    /// `sched_setaffinity(2)`.
    SchedSetaffinity,
    /// `dup(2)`.
    Dup,
    /// `dup2(2)` (`x86_64` legacy).
    Dup2,
    /// `dup3(2)`.
    Dup3,
    /// `nanosleep(2)`.
    Nanosleep,
    /// `clock_nanosleep(2)`.
    ClockNanosleep,
    /// `gettimeofday(2)`.
    Gettimeofday,
    /// `getrusage(2)`.
    Getrusage,
    /// `getpid(2)`.
    Getpid,
    /// `getppid(2)`.
    Getppid,
    /// `gettid(2)`.
    Gettid,
    /// `getuid(2)`.
    Getuid,
    /// `geteuid(2)`.
    Geteuid,
    /// `getgid(2)`.
    Getgid,
    /// `getegid(2)`.
    Getegid,
    /// `getgroups(2)`.
    Getgroups,
    /// `umask(2)`.
    Umask,
    /// `socket(2)`.
    Socket,
    /// `connect(2)`.
    Connect,
    /// `accept(2)`.
    Accept,
    /// `sendto(2)`.
    Sendto,
    /// `recvfrom(2)`.
    Recvfrom,
    /// `sendmsg(2)`.
    Sendmsg,
    /// `recvmsg(2)`.
    Recvmsg,
    /// `shutdown(2)`.
    Shutdown,
    /// `bind(2)`.
    Bind,
    /// `listen(2)`.
    Listen,
    /// `clone(2)`.
    Clone,
    /// `clone3(2)`.
    Clone3,
    /// `fork(2)` (`x86_64` legacy).
    Fork,
    /// `vfork(2)` (`x86_64` legacy).
    Vfork,
    /// `execve(2)`.
    Execve,
    /// `execveat(2)`.
    ExecveAt,
    /// `_exit(2)`.
    Exit,
    /// `exit_group(2)`.
    ExitGroup,
    /// `wait4(2)`.
    Wait4,
    /// `waitid(2)`.
    Waitid,
    /// `kill(2)`.
    Kill,
    /// `tkill(2)`.
    Tkill,
    /// `tgkill(2)`.
    Tgkill,
    /// `rt_sigpending(2)`.
    RtSigpending,
    /// `sigaltstack(2)`.
    Sigaltstack,
    /// `prctl(2)`.
    Prctl,
    /// `getrlimit(2)` (`x86_64`).
    Getrlimit,
    /// `setrlimit(2)` (`x86_64`).
    Setrlimit,
    /// `getpgid(2)`.
    Getpgid,
    /// `getpgrp(2)` (`x86_64`).
    Getpgrp,
    /// `setpgid(2)`.
    Setpgid,
    /// `getsid(2)`.
    Getsid,
    /// `setsid(2)`.
    Setsid,
    /// `setresuid(2)`.
    Setresuid,
    /// `getresuid(2)`.
    Getresuid,
    /// `setresgid(2)`.
    Setresgid,
    /// `getresgid(2)`.
    Getresgid,
    /// `set_robust_list(2)`.
    SetRobustList,
    /// `get_robust_list(2)`.
    GetRobustList,
    /// `uname(2)`.
    Uname,
    /// `fcntl(2)`.
    Fcntl,
    /// `flock(2)`.
    Flock,
    /// `fsync(2)`.
    Fsync,
    /// `fdatasync(2)`.
    Fdatasync,
    /// `truncate(2)`.
    Truncate,
    /// `ftruncate(2)`.
    Ftruncate,
    /// `getcwd(2)`.
    Getcwd,
    /// `chdir(2)`.
    Chdir,
    /// `fchdir(2)`.
    Fchdir,
    /// `rename(2)` (`x86_64` legacy).
    Rename,
    /// `renameat(2)`.
    RenameAt,
    /// `renameat2(2)`.
    RenameAt2,
    /// `mkdir(2)` (`x86_64` legacy).
    Mkdir,
    /// `mkdirat(2)`.
    MkdirAt,
    /// `rmdir(2)` (`x86_64` legacy).
    Rmdir,
    /// `link(2)` (`x86_64` legacy).
    Link,
    /// `linkat(2)`.
    LinkAt,
    /// `unlink(2)` (`x86_64` legacy).
    Unlink,
    /// `unlinkat(2)`.
    UnlinkAt,
    /// `symlink(2)` (`x86_64` legacy).
    Symlink,
    /// `symlinkat(2)`.
    SymlinkAt,
    /// `readlink(2)` (`x86_64` legacy).
    Readlink,
    /// `readlinkat(2)`.
    ReadlinkAt,
    /// `chmod(2)` (`x86_64` legacy).
    Chmod,
    /// `fchmod(2)`.
    Fchmod,
    /// `fchmodat(2)`.
    FchmodAt,
    /// `chown(2)` (`x86_64` legacy).
    Chown,
    /// `fchown(2)`.
    Fchown,
    /// `lchown(2)` (`x86_64` legacy).
    Lchown,
    /// `fchownat(2)`.
    FchownAt,
    /// `utimensat(2)`.
    Utimensat,
    /// `getdents64(2)`.
    Getdents64,
    /// `arch_prctl(2)` (`x86_64`).
    ArchPrctl,
    /// `futex(2)`.
    Futex,
    /// `set_tid_address(2)`.
    SetTidAddress,
    /// `clock_gettime(2)`.
    ClockGettime,
    /// `clock_getres(2)`.
    ClockGetres,
    /// `epoll_create1(2)`.
    EpollCreate1,
    /// `epoll_create(2)` (`x86_64` legacy).
    EpollCreate,
    /// `epoll_ctl(2)`.
    EpollCtl,
    /// `epoll_wait(2)` (`x86_64` legacy).
    EpollWait,
    /// `epoll_pwait(2)`.
    EpollPwait,
    /// `eventfd(2)` (`x86_64` legacy).
    Eventfd,
    /// `eventfd2(2)`.
    Eventfd2,
    /// `signalfd(2)` (`x86_64` legacy).
    Signalfd,
    /// `signalfd4(2)`.
    Signalfd4,
    /// `timerfd_create(2)`.
    TimerfdCreate,
    /// `timerfd_settime(2)`.
    TimerfdSettime,
    /// `timerfd_gettime(2)`.
    TimerfdGettime,
    /// `socketpair(2)`.
    Socketpair,
    /// `accept4(2)`.
    Accept4,
    /// `getsockname(2)`.
    Getsockname,
    /// `getpeername(2)`.
    Getpeername,
    /// `setsockopt(2)`.
    Setsockopt,
    /// `getsockopt(2)`.
    Getsockopt,
    /// `prlimit64(2)`.
    Prlimit64,
    /// `getrandom(2)`.
    Getrandom,
    /// `memfd_create(2)`.
    MemfdCreate,
}

impl LinuxSyscall {
    /// Decodes a raw syscall number `nr` for `arch`.
    ///
    /// Returns `None` for unrecognized syscall numbers (which the dispatcher
    /// must report to userspace as `-ENOSYS`).
    pub const fn decode(arch: Arch, nr: usize) -> Option<Self> {
        match arch {
            Arch::X86_64 => Self::decode_x86_64(nr),
            Arch::Aarch64 => Self::decode_aarch64(nr),
        }
    }

    const fn decode_x86_64(nr: usize) -> Option<Self> {
        use x86_64::nr as n;
        match nr {
            n::READ => Some(Self::Read),
            n::WRITE => Some(Self::Write),
            n::OPEN => Some(Self::Open),
            n::CLOSE => Some(Self::Close),
            n::STAT => Some(Self::Stat),
            n::FSTAT => Some(Self::Fstat),
            n::LSTAT => Some(Self::Lstat),
            n::POLL => Some(Self::Poll),
            n::LSEEK => Some(Self::Lseek),
            n::MMAP => Some(Self::Mmap),
            n::MPROTECT => Some(Self::Mprotect),
            n::MUNMAP => Some(Self::Munmap),
            n::BRK => Some(Self::Brk),
            n::RT_SIGACTION => Some(Self::RtSigaction),
            n::RT_SIGPROCMASK => Some(Self::RtSigprocmask),
            n::RT_SIGRETURN => Some(Self::RtSigreturn),
            n::IOCTL => Some(Self::Ioctl),
            n::PREAD64 => Some(Self::Pread64),
            n::PWRITE64 => Some(Self::Pwrite64),
            n::READV => Some(Self::Readv),
            n::WRITEV => Some(Self::Writev),
            n::ACCESS => Some(Self::Access),
            n::PIPE => Some(Self::Pipe),
            n::SCHED_YIELD => Some(Self::SchedYield),
            n::MREMAP => Some(Self::Mremap),
            n::MSYNC => Some(Self::Msync),
            n::MADVISE => Some(Self::Madvise),
            n::DUP => Some(Self::Dup),
            n::DUP2 => Some(Self::Dup2),
            n::NANOSLEEP => Some(Self::Nanosleep),
            n::GETPID => Some(Self::Getpid),
            n::SOCKET => Some(Self::Socket),
            n::CONNECT => Some(Self::Connect),
            n::ACCEPT => Some(Self::Accept),
            n::SENDTO => Some(Self::Sendto),
            n::RECVFROM => Some(Self::Recvfrom),
            n::SENDMSG => Some(Self::Sendmsg),
            n::RECVMSG => Some(Self::Recvmsg),
            n::SHUTDOWN => Some(Self::Shutdown),
            n::BIND => Some(Self::Bind),
            n::LISTEN => Some(Self::Listen),
            n::GETSOCKNAME => Some(Self::Getsockname),
            n::GETPEERNAME => Some(Self::Getpeername),
            n::SOCKETPAIR => Some(Self::Socketpair),
            n::SETSOCKOPT => Some(Self::Setsockopt),
            n::GETSOCKOPT => Some(Self::Getsockopt),
            n::CLONE => Some(Self::Clone),
            n::FORK => Some(Self::Fork),
            n::VFORK => Some(Self::Vfork),
            n::EXECVE => Some(Self::Execve),
            n::EXIT => Some(Self::Exit),
            n::WAIT4 => Some(Self::Wait4),
            n::KILL => Some(Self::Kill),
            n::UNAME => Some(Self::Uname),
            n::FCNTL => Some(Self::Fcntl),
            n::FLOCK => Some(Self::Flock),
            n::FSYNC => Some(Self::Fsync),
            n::FDATASYNC => Some(Self::Fdatasync),
            n::TRUNCATE => Some(Self::Truncate),
            n::FTRUNCATE => Some(Self::Ftruncate),
            n::GETCWD => Some(Self::Getcwd),
            n::CHDIR => Some(Self::Chdir),
            n::FCHDIR => Some(Self::Fchdir),
            n::RENAME => Some(Self::Rename),
            n::MKDIR => Some(Self::Mkdir),
            n::RMDIR => Some(Self::Rmdir),
            n::LINK => Some(Self::Link),
            n::UNLINK => Some(Self::Unlink),
            n::SYMLINK => Some(Self::Symlink),
            n::READLINK => Some(Self::Readlink),
            n::CHMOD => Some(Self::Chmod),
            n::FCHMOD => Some(Self::Fchmod),
            n::CHOWN => Some(Self::Chown),
            n::FCHOWN => Some(Self::Fchown),
            n::LCHOWN => Some(Self::Lchown),
            n::UMASK => Some(Self::Umask),
            n::GETTIMEOFDAY => Some(Self::Gettimeofday),
            n::GETRLIMIT => Some(Self::Getrlimit),
            n::GETRUSAGE => Some(Self::Getrusage),
            n::GETUID => Some(Self::Getuid),
            n::GETGID => Some(Self::Getgid),
            n::GETEUID => Some(Self::Geteuid),
            n::GETEGID => Some(Self::Getegid),
            n::SETPGID => Some(Self::Setpgid),
            n::GETPPID => Some(Self::Getppid),
            n::GETPGRP => Some(Self::Getpgrp),
            n::SETSID => Some(Self::Setsid),
            n::GETGROUPS => Some(Self::Getgroups),
            n::SETRESUID => Some(Self::Setresuid),
            n::GETRESUID => Some(Self::Getresuid),
            n::SETRESGID => Some(Self::Setresgid),
            n::GETRESGID => Some(Self::Getresgid),
            n::GETPGID => Some(Self::Getpgid),
            n::GETSID => Some(Self::Getsid),
            n::RT_SIGPENDING => Some(Self::RtSigpending),
            n::SIGALTSTACK => Some(Self::Sigaltstack),
            n::STATFS => Some(Self::Statfs),
            n::FSTATFS => Some(Self::Fstatfs),
            n::PRCTL => Some(Self::Prctl),
            n::ARCH_PRCTL => Some(Self::ArchPrctl),
            n::SETRLIMIT => Some(Self::Setrlimit),
            n::CHROOT => Some(Self::Chroot),
            n::GETTID => Some(Self::Gettid),
            n::TKILL => Some(Self::Tkill),
            n::FUTEX => Some(Self::Futex),
            n::SCHED_SETAFFINITY => Some(Self::SchedSetaffinity),
            n::SCHED_GETAFFINITY => Some(Self::SchedGetaffinity),
            n::EPOLL_CREATE => Some(Self::EpollCreate),
            n::GETDENTS64 => Some(Self::Getdents64),
            n::SET_TID_ADDRESS => Some(Self::SetTidAddress),
            n::CLOCK_GETTIME => Some(Self::ClockGettime),
            n::CLOCK_GETRES => Some(Self::ClockGetres),
            n::CLOCK_NANOSLEEP => Some(Self::ClockNanosleep),
            n::EXIT_GROUP => Some(Self::ExitGroup),
            n::EPOLL_WAIT => Some(Self::EpollWait),
            n::EPOLL_CTL => Some(Self::EpollCtl),
            n::TGKILL => Some(Self::Tgkill),
            n::WAITID => Some(Self::Waitid),
            n::OPENAT => Some(Self::OpenAt),
            n::MKDIRAT => Some(Self::MkdirAt),
            n::FCHOWNAT => Some(Self::FchownAt),
            n::NEWFSTATAT => Some(Self::NewFstatAt),
            n::UNLINKAT => Some(Self::UnlinkAt),
            n::RENAMEAT => Some(Self::RenameAt),
            n::LINKAT => Some(Self::LinkAt),
            n::SYMLINKAT => Some(Self::SymlinkAt),
            n::READLINKAT => Some(Self::ReadlinkAt),
            n::FCHMODAT => Some(Self::FchmodAt),
            n::FACCESSAT => Some(Self::FaccessAt),
            n::PPOLL => Some(Self::Ppoll),
            n::SET_ROBUST_LIST => Some(Self::SetRobustList),
            n::GET_ROBUST_LIST => Some(Self::GetRobustList),
            n::UTIMENSAT => Some(Self::Utimensat),
            n::EPOLL_PWAIT => Some(Self::EpollPwait),
            n::SIGNALFD => Some(Self::Signalfd),
            n::TIMERFD_CREATE => Some(Self::TimerfdCreate),
            n::EVENTFD => Some(Self::Eventfd),
            n::TIMERFD_SETTIME => Some(Self::TimerfdSettime),
            n::TIMERFD_GETTIME => Some(Self::TimerfdGettime),
            n::ACCEPT4 => Some(Self::Accept4),
            n::SIGNALFD4 => Some(Self::Signalfd4),
            n::EVENTFD2 => Some(Self::Eventfd2),
            n::EPOLL_CREATE1 => Some(Self::EpollCreate1),
            n::DUP3 => Some(Self::Dup3),
            n::PIPE2 => Some(Self::Pipe2),
            n::PRLIMIT64 => Some(Self::Prlimit64),
            n::RENAMEAT2 => Some(Self::RenameAt2),
            n::GETRANDOM => Some(Self::Getrandom),
            n::MEMFD_CREATE => Some(Self::MemfdCreate),
            n::EXECVEAT => Some(Self::ExecveAt),
            n::STATX => Some(Self::Statx),
            n::CLONE3 => Some(Self::Clone3),
            n::FACCESSAT2 => Some(Self::FaccessAt2),
            _ => None,
        }
    }

    const fn decode_aarch64(nr: usize) -> Option<Self> {
        use aarch64::nr as n;
        match nr {
            n::GETCWD => Some(Self::Getcwd),
            n::EVENTFD2 => Some(Self::Eventfd2),
            n::EPOLL_CREATE1 => Some(Self::EpollCreate1),
            n::EPOLL_CTL => Some(Self::EpollCtl),
            n::EPOLL_PWAIT => Some(Self::EpollPwait),
            n::DUP => Some(Self::Dup),
            n::DUP3 => Some(Self::Dup3),
            n::FCNTL => Some(Self::Fcntl),
            n::IOCTL => Some(Self::Ioctl),
            n::FLOCK => Some(Self::Flock),
            n::MKDIRAT => Some(Self::MkdirAt),
            n::UNLINKAT => Some(Self::UnlinkAt),
            n::SYMLINKAT => Some(Self::SymlinkAt),
            n::LINKAT => Some(Self::LinkAt),
            n::RENAMEAT => Some(Self::RenameAt),
            n::STATFS => Some(Self::Statfs),
            n::FSTATFS => Some(Self::Fstatfs),
            n::TRUNCATE => Some(Self::Truncate),
            n::FTRUNCATE => Some(Self::Ftruncate),
            n::FACCESSAT => Some(Self::FaccessAt),
            n::CHDIR => Some(Self::Chdir),
            n::FCHDIR => Some(Self::Fchdir),
            n::CHROOT => Some(Self::Chroot),
            n::FCHMOD => Some(Self::Fchmod),
            n::FCHMODAT => Some(Self::FchmodAt),
            n::FCHOWNAT => Some(Self::FchownAt),
            n::FCHOWN => Some(Self::Fchown),
            n::OPENAT => Some(Self::OpenAt),
            n::CLOSE => Some(Self::Close),
            n::PIPE2 => Some(Self::Pipe2),
            n::GETDENTS64 => Some(Self::Getdents64),
            n::LSEEK => Some(Self::Lseek),
            n::READ => Some(Self::Read),
            n::WRITE => Some(Self::Write),
            n::READV => Some(Self::Readv),
            n::WRITEV => Some(Self::Writev),
            n::PREAD64 => Some(Self::Pread64),
            n::PWRITE64 => Some(Self::Pwrite64),
            n::PPOLL => Some(Self::Ppoll),
            n::SIGNALFD4 => Some(Self::Signalfd4),
            n::READLINKAT => Some(Self::ReadlinkAt),
            n::NEWFSTATAT => Some(Self::NewFstatAt),
            n::FSTAT => Some(Self::Fstat),
            n::FSYNC => Some(Self::Fsync),
            n::FDATASYNC => Some(Self::Fdatasync),
            n::TIMERFD_CREATE => Some(Self::TimerfdCreate),
            n::TIMERFD_SETTIME => Some(Self::TimerfdSettime),
            n::TIMERFD_GETTIME => Some(Self::TimerfdGettime),
            n::UTIMENSAT => Some(Self::Utimensat),
            n::EXIT => Some(Self::Exit),
            n::EXIT_GROUP => Some(Self::ExitGroup),
            n::WAITID => Some(Self::Waitid),
            n::SET_TID_ADDRESS => Some(Self::SetTidAddress),
            n::FUTEX => Some(Self::Futex),
            n::SET_ROBUST_LIST => Some(Self::SetRobustList),
            n::GET_ROBUST_LIST => Some(Self::GetRobustList),
            n::NANOSLEEP => Some(Self::Nanosleep),
            n::CLOCK_GETTIME => Some(Self::ClockGettime),
            n::CLOCK_GETRES => Some(Self::ClockGetres),
            n::CLOCK_NANOSLEEP => Some(Self::ClockNanosleep),
            n::SCHED_SETAFFINITY => Some(Self::SchedSetaffinity),
            n::SCHED_GETAFFINITY => Some(Self::SchedGetaffinity),
            n::SCHED_YIELD => Some(Self::SchedYield),
            n::KILL => Some(Self::Kill),
            n::TKILL => Some(Self::Tkill),
            n::TGKILL => Some(Self::Tgkill),
            n::SIGALTSTACK => Some(Self::Sigaltstack),
            n::RT_SIGACTION => Some(Self::RtSigaction),
            n::RT_SIGPROCMASK => Some(Self::RtSigprocmask),
            n::RT_SIGPENDING => Some(Self::RtSigpending),
            n::RT_SIGRETURN => Some(Self::RtSigreturn),
            n::SETRESUID => Some(Self::Setresuid),
            n::GETRESUID => Some(Self::Getresuid),
            n::SETRESGID => Some(Self::Setresgid),
            n::GETRESGID => Some(Self::Getresgid),
            n::SETPGID => Some(Self::Setpgid),
            n::GETPGID => Some(Self::Getpgid),
            n::GETSID => Some(Self::Getsid),
            n::SETSID => Some(Self::Setsid),
            n::GETGROUPS => Some(Self::Getgroups),
            n::UNAME => Some(Self::Uname),
            n::GETRUSAGE => Some(Self::Getrusage),
            n::UMASK => Some(Self::Umask),
            n::PRCTL => Some(Self::Prctl),
            n::GETTIMEOFDAY => Some(Self::Gettimeofday),
            n::GETPID => Some(Self::Getpid),
            n::GETPPID => Some(Self::Getppid),
            n::GETUID => Some(Self::Getuid),
            n::GETEUID => Some(Self::Geteuid),
            n::GETGID => Some(Self::Getgid),
            n::GETEGID => Some(Self::Getegid),
            n::GETTID => Some(Self::Gettid),
            n::SOCKET => Some(Self::Socket),
            n::SOCKETPAIR => Some(Self::Socketpair),
            n::BIND => Some(Self::Bind),
            n::LISTEN => Some(Self::Listen),
            n::ACCEPT => Some(Self::Accept),
            n::CONNECT => Some(Self::Connect),
            n::GETSOCKNAME => Some(Self::Getsockname),
            n::GETPEERNAME => Some(Self::Getpeername),
            n::SENDTO => Some(Self::Sendto),
            n::RECVFROM => Some(Self::Recvfrom),
            n::SETSOCKOPT => Some(Self::Setsockopt),
            n::GETSOCKOPT => Some(Self::Getsockopt),
            n::SHUTDOWN => Some(Self::Shutdown),
            n::SENDMSG => Some(Self::Sendmsg),
            n::RECVMSG => Some(Self::Recvmsg),
            n::BRK => Some(Self::Brk),
            n::MUNMAP => Some(Self::Munmap),
            n::MREMAP => Some(Self::Mremap),
            n::CLONE => Some(Self::Clone),
            n::EXECVE => Some(Self::Execve),
            n::MMAP => Some(Self::Mmap),
            n::MPROTECT => Some(Self::Mprotect),
            n::MSYNC => Some(Self::Msync),
            n::MADVISE => Some(Self::Madvise),
            n::ACCEPT4 => Some(Self::Accept4),
            n::WAIT4 => Some(Self::Wait4),
            n::PRLIMIT64 => Some(Self::Prlimit64),
            n::RENAMEAT2 => Some(Self::RenameAt2),
            n::GETRANDOM => Some(Self::Getrandom),
            n::MEMFD_CREATE => Some(Self::MemfdCreate),
            n::EXECVEAT => Some(Self::ExecveAt),
            n::STATX => Some(Self::Statx),
            n::CLONE3 => Some(Self::Clone3),
            n::FACCESSAT2 => Some(Self::FaccessAt2),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shared_syscalls_decode_identically_on_x86_64_and_aarch64() {
        let pairs = [
            (x86_64::nr::READ, aarch64::nr::READ, LinuxSyscall::Read),
            (x86_64::nr::WRITE, aarch64::nr::WRITE, LinuxSyscall::Write),
            (x86_64::nr::CLOSE, aarch64::nr::CLOSE, LinuxSyscall::Close),
            (x86_64::nr::MMAP, aarch64::nr::MMAP, LinuxSyscall::Mmap),
            (
                x86_64::nr::MUNMAP,
                aarch64::nr::MUNMAP,
                LinuxSyscall::Munmap,
            ),
            (x86_64::nr::BRK, aarch64::nr::BRK, LinuxSyscall::Brk),
            (x86_64::nr::FUTEX, aarch64::nr::FUTEX, LinuxSyscall::Futex),
            (
                x86_64::nr::CLOCK_GETTIME,
                aarch64::nr::CLOCK_GETTIME,
                LinuxSyscall::ClockGettime,
            ),
            (x86_64::nr::UNAME, aarch64::nr::UNAME, LinuxSyscall::Uname),
            (x86_64::nr::EXIT, aarch64::nr::EXIT, LinuxSyscall::Exit),
            (
                x86_64::nr::EXIT_GROUP,
                aarch64::nr::EXIT_GROUP,
                LinuxSyscall::ExitGroup,
            ),
            (
                x86_64::nr::GETRANDOM,
                aarch64::nr::GETRANDOM,
                LinuxSyscall::Getrandom,
            ),
            (
                x86_64::nr::CLONE3,
                aarch64::nr::CLONE3,
                LinuxSyscall::Clone3,
            ),
            (
                x86_64::nr::GETTIMEOFDAY,
                aarch64::nr::GETTIMEOFDAY,
                LinuxSyscall::Gettimeofday,
            ),
            (
                x86_64::nr::CLOCK_NANOSLEEP,
                aarch64::nr::CLOCK_NANOSLEEP,
                LinuxSyscall::ClockNanosleep,
            ),
            (
                x86_64::nr::SCHED_GETAFFINITY,
                aarch64::nr::SCHED_GETAFFINITY,
                LinuxSyscall::SchedGetaffinity,
            ),
            (
                x86_64::nr::FCHMOD,
                aarch64::nr::FCHMOD,
                LinuxSyscall::Fchmod,
            ),
            (
                x86_64::nr::FCHMODAT,
                aarch64::nr::FCHMODAT,
                LinuxSyscall::FchmodAt,
            ),
            (
                x86_64::nr::FCHOWN,
                aarch64::nr::FCHOWN,
                LinuxSyscall::Fchown,
            ),
            (
                x86_64::nr::FCHOWNAT,
                aarch64::nr::FCHOWNAT,
                LinuxSyscall::FchownAt,
            ),
            (
                x86_64::nr::UTIMENSAT,
                aarch64::nr::UTIMENSAT,
                LinuxSyscall::Utimensat,
            ),
            (
                x86_64::nr::EXECVEAT,
                aarch64::nr::EXECVEAT,
                LinuxSyscall::ExecveAt,
            ),
            (
                x86_64::nr::SETRESUID,
                aarch64::nr::SETRESUID,
                LinuxSyscall::Setresuid,
            ),
            (
                x86_64::nr::SETRESGID,
                aarch64::nr::SETRESGID,
                LinuxSyscall::Setresgid,
            ),
        ];

        for (x_nr, a_nr, expected) in pairs {
            assert_eq!(LinuxSyscall::decode(Arch::X86_64, x_nr), Some(expected));
            assert_eq!(LinuxSyscall::decode(Arch::Aarch64, a_nr), Some(expected));
        }

        assert_eq!(
            LinuxSyscall::decode(Arch::X86_64, x86_64::nr::ARCH_PRCTL),
            Some(LinuxSyscall::ArchPrctl)
        );
        assert_eq!(LinuxSyscall::decode(Arch::Aarch64, 9999), None);
        assert_eq!(LinuxSyscall::decode(Arch::X86_64, 9999), None);
    }

    #[test]
    fn arch_prctl_codes_round_trip() {
        use x86_64::ArchPrctlOp;
        assert_eq!(ArchPrctlOp::from_raw(0x1001), Some(ArchPrctlOp::SetGs));
        assert_eq!(ArchPrctlOp::from_raw(0x1002), Some(ArchPrctlOp::SetFs));
        assert_eq!(ArchPrctlOp::from_raw(0x1003), Some(ArchPrctlOp::GetFs));
        assert_eq!(ArchPrctlOp::from_raw(0x1004), Some(ArchPrctlOp::GetGs));
        assert_eq!(ArchPrctlOp::from_raw(0x1005), None);
    }
}
