//! Linux ABI virtual filesystem contracts (`/proc`, `/sys`, `/dev`) and
//! unified-vs-sysroot namespace path routing.
//!
//! Reference: Linux `proc(5)` and `sysfs(5)` manual pages.

/// Parsed path inside the Linux `/proc` ABI virtual filesystem.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProcPath<'a> {
    /// `/proc` root directory.
    Root,
    /// `/proc/self` symlink pointing to the caller's PID.
    SelfLink,
    /// `/proc/thread-self` symlink pointing to `<pid>/task/<tid>`.
    ThreadSelfLink,
    /// `/proc/cpuinfo`.
    CpuInfo,
    /// `/proc/meminfo`.
    MemInfo,
    /// `/proc/uptime`.
    Uptime,
    /// `/proc/mounts` (or `/proc/self/mounts`).
    Mounts,
    /// `/proc/version`.
    Version,
    /// A per-process directory or entry under `/proc/<pid>` (or `/proc/self/...`).
    Process {
        /// Numeric PID, or `None` when addressed via `/proc/self/...`.
        pid: Option<u32>,
        /// Entry inside the process directory.
        entry: ProcPidEntry<'a>,
    },
}

/// Entry inside `/proc/<pid>/` (or `/proc/self/`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProcPidEntry<'a> {
    /// `/proc/<pid>` directory itself.
    Dir,
    /// `/proc/<pid>/status`.
    Status,
    /// `/proc/<pid>/cmdline`.
    Cmdline,
    /// `/proc/<pid>/maps`.
    Maps,
    /// `/proc/<pid>/exe` symlink.
    Exe,
    /// `/proc/<pid>/cwd` symlink.
    Cwd,
    /// `/proc/<pid>/fd` directory.
    FdDir,
    /// `/proc/<pid>/fd/<n>` descriptor symlink.
    Fd(u32),
    /// `/proc/<pid>/mounts`.
    Mounts,
    /// `/proc/<pid>/stat`.
    Stat,
    /// Unrecognized path inside `/proc/<pid>/` (returns `ENOENT`).
    Unknown(&'a str),
}

/// Parses a path relative to `/proc` (leading and trailing slashes tolerated).
///
/// Returns `None` if the path does not name a supported `/proc` entry.
pub fn parse_proc_path(path: &str) -> Option<ProcPath<'_>> {
    let trimmed = path.trim_matches('/');
    if trimmed.is_empty() {
        return Some(ProcPath::Root);
    }
    let (head, rest) = match trimmed.split_once('/') {
        Some((h, r)) => (h, Some(r.trim_matches('/'))),
        None => (trimmed, None),
    };

    match (head, rest) {
        ("self", None | Some("")) => Some(ProcPath::SelfLink),
        ("thread-self", None | Some("")) => Some(ProcPath::ThreadSelfLink),
        ("cpuinfo", None | Some("")) => Some(ProcPath::CpuInfo),
        ("meminfo", None | Some("")) => Some(ProcPath::MemInfo),
        ("uptime", None | Some("")) => Some(ProcPath::Uptime),
        ("mounts", None | Some("")) => Some(ProcPath::Mounts),
        ("version", None | Some("")) => Some(ProcPath::Version),
        ("self", Some(sub)) => Some(ProcPath::Process {
            pid: None,
            entry: parse_pid_entry(sub),
        }),
        (digits, sub) => {
            let pid = digits.parse::<u32>().ok()?;
            let entry = match sub {
                None | Some("") => ProcPidEntry::Dir,
                Some(s) => parse_pid_entry(s),
            };
            Some(ProcPath::Process {
                pid: Some(pid),
                entry,
            })
        }
    }
}

fn parse_pid_entry(sub: &str) -> ProcPidEntry<'_> {
    match sub {
        "status" => ProcPidEntry::Status,
        "cmdline" => ProcPidEntry::Cmdline,
        "maps" => ProcPidEntry::Maps,
        "exe" => ProcPidEntry::Exe,
        "cwd" => ProcPidEntry::Cwd,
        "fd" => ProcPidEntry::FdDir,
        "mounts" => ProcPidEntry::Mounts,
        "stat" => ProcPidEntry::Stat,
        other => {
            if let Some(fd_str) = other.strip_prefix("fd/")
                && let Ok(fd) = fd_str.parse::<u32>()
            {
                return ProcPidEntry::Fd(fd);
            }
            ProcPidEntry::Unknown(other)
        }
    }
}

/// Top-level Linux `/sys` hierarchy domain.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SysDomain {
    /// `/sys/bus/...` (e.g. PCI devices).
    Bus,
    /// `/sys/class/...` (e.g. `drm`, `input`, `block`).
    Class,
    /// `/sys/devices/...`.
    Devices,
    /// `/sys/dev/...` (`char` and `block` major:minor links).
    Dev,
}

/// Classifies a path relative to `/sys` into its top-level [`SysDomain`].
pub fn classify_sys_path(path: &str) -> Option<SysDomain> {
    let head = path.trim_matches('/').split('/').next()?;
    match head {
        "bus" => Some(SysDomain::Bus),
        "class" => Some(SysDomain::Class),
        "devices" => Some(SysDomain::Devices),
        "dev" => Some(SysDomain::Dev),
        _ => None,
    }
}

/// Standard Linux `/dev` ABI device nodes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DevNode<'a> {
    /// `/dev/null` (maps to Ferric `null:`).
    Null,
    /// `/dev/zero` (maps to Ferric `zero:`).
    Zero,
    /// `/dev/full`.
    Full,
    /// `/dev/random` or `/dev/urandom` (maps to Ferric `rand:`).
    Random,
    /// `/dev/tty`.
    Tty,
    /// `/dev/ptmx`.
    Ptmx,
    /// `/dev/shm` or a path beneath it (shared memory `tmpfs`).
    Shm(&'a str),
    /// `/dev/dri/<name>` (DRM/KMS `card*` or `renderD*` node).
    Dri(&'a str),
    /// `/dev/input/<name>` (`evdev` `event*` node).
    Input(&'a str),
}

/// Classifies a path relative to `/dev` into a known Linux ABI [`DevNode`].
pub fn classify_dev_path(path: &str) -> Option<DevNode<'_>> {
    let trimmed = path.trim_matches('/');
    match trimmed {
        "null" => Some(DevNode::Null),
        "zero" => Some(DevNode::Zero),
        "full" => Some(DevNode::Full),
        "random" | "urandom" => Some(DevNode::Random),
        "tty" => Some(DevNode::Tty),
        "ptmx" => Some(DevNode::Ptmx),
        "shm" => Some(DevNode::Shm("")),
        other => {
            if let Some(rest) = other.strip_prefix("shm/") {
                Some(DevNode::Shm(rest))
            } else if let Some(rest) = other.strip_prefix("dri/") {
                if !rest.is_empty() {
                    Some(DevNode::Dri(rest))
                } else {
                    None
                }
            } else if let Some(rest) = other.strip_prefix("input/") {
                if !rest.is_empty() {
                    Some(DevNode::Input(rest))
                } else {
                    None
                }
            } else {
                None
            }
        }
    }
}

/// Destination selected by [`route_linux_path`] for an absolute Linux path.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LinuxMountTarget<'a> {
    /// Route to `procfsd` (`/proc`).
    Proc(&'a str),
    /// Route to `sysfsd` (`/sys`).
    Sys(&'a str),
    /// Route to `devfsd` (`/dev`).
    Dev(&'a str),
    /// Route to shared `tmpfs` (`/tmp` or `/run`).
    Tmpfs {
        /// Mount root (`"tmp"` or `"run"`).
        mount: &'static str,
        /// Path relative to the mount root.
        relative: &'a str,
    },
    /// Route to the active root filesystem (unified `/` or optional Linux
    /// sysroot/ext4 rootfs prefix).
    RootFs(&'a str),
}

/// Routes a normalized absolute Linux path to either one of the shared Linux
/// ABI virtual filesystems (`/proc`, `/sys`, `/dev`, `/tmp`, `/run`) or the
/// process's root filesystem (unified `/` or optional Linux sysroot).
///
/// Shared ABI mounts are always resolved from Ferric's host services even when
/// a Linux process runs inside an isolated sysroot/ext4 rootfs, ensuring PIDs,
/// descriptors, devices, and Wayland sockets match across both namespaces.
pub fn route_linux_path(abs_path: &str) -> LinuxMountTarget<'_> {
    let trimmed = abs_path.trim_start_matches('/');
    if let Some(rest) = strip_mount(trimmed, "proc") {
        LinuxMountTarget::Proc(rest)
    } else if let Some(rest) = strip_mount(trimmed, "sys") {
        LinuxMountTarget::Sys(rest)
    } else if let Some(rest) = strip_mount(trimmed, "dev") {
        LinuxMountTarget::Dev(rest)
    } else if let Some(rest) = strip_mount(trimmed, "tmp") {
        LinuxMountTarget::Tmpfs {
            mount: "tmp",
            relative: rest,
        }
    } else if let Some(rest) = strip_mount(trimmed, "run") {
        LinuxMountTarget::Tmpfs {
            mount: "run",
            relative: rest,
        }
    } else {
        LinuxMountTarget::RootFs(trimmed)
    }
}

fn strip_mount<'a>(trimmed: &'a str, mount: &str) -> Option<&'a str> {
    if trimmed == mount {
        Some("")
    } else {
        trimmed
            .strip_prefix(mount)
            .and_then(|rest| rest.strip_prefix('/'))
    }
}

/// Normalizes a POSIX `path` relative to an absolute `cwd`, collapsing
/// repeated slashes, `.` components, and `..` components without clamping past
/// `/`.
#[cfg(feature = "alloc")]
pub fn normalize_posix_path(cwd: &str, path: &str) -> alloc::string::String {
    use alloc::{string::String, vec::Vec};

    let mut stack: Vec<&str> = Vec::new();
    if !path.starts_with('/') {
        for part in cwd.split('/') {
            match part {
                "" | "." => {}
                ".." => {
                    stack.pop();
                }
                other => stack.push(other),
            }
        }
    }
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                stack.pop();
            }
            other => stack.push(other),
        }
    }
    if stack.is_empty() {
        return String::from("/");
    }
    let mut out = String::new();
    for part in stack {
        out.push('/');
        out.push_str(part);
    }
    out
}

/// Standard Linux `statfs(2)` filesystem type magic constants (`f_type`).
pub mod fs_magic {
    /// `proc` (`/proc`) superblock magic (`PROC_SUPER_MAGIC`).
    pub const PROC_SUPER_MAGIC: i64 = 0x9fa0;
    /// `sysfs` (`/sys`) superblock magic (`SYSFS_MAGIC`).
    pub const SYSFS_MAGIC: i64 = 0x6265_6572;
    /// `tmpfs` / `devtmpfs` (`/dev`, `/tmp`, `/run`) superblock magic (`TMPFS_MAGIC`).
    pub const TMPFS_MAGIC: i64 = 0x0102_1994;
    /// `ext4` superblock magic (`EXT4_SUPER_MAGIC`).
    pub const EXT4_SUPER_MAGIC: i64 = 0xef53;
    /// FAT/VFAT superblock magic (`MSDOS_SUPER_MAGIC`).
    pub const MSDOS_SUPER_MAGIC: i64 = 0x4d44;
    /// Ferric/Redox native root filesystem (`RedoxFS`) synthetic magic.
    pub const REDOXFS_MAGIC: i64 = 0x5245_4458;
}

/// Maps a Redox scheme name (such as `"procfs"`, `"sysfs"`, `"dev"`, `"tmp"`,
/// `"ext4-linux"`, `"file"`) to its Linux `statfs(2)` `f_type` magic number.
#[must_use]
pub fn fs_magic_for_scheme(scheme: &str) -> i64 {
    match scheme {
        "procfs" | "proc" => fs_magic::PROC_SUPER_MAGIC,
        "sysfs" | "sys" => fs_magic::SYSFS_MAGIC,
        "dev" | "tmp" | "run" | "null" | "zero" | "rand" | "ramfs" => fs_magic::TMPFS_MAGIC,
        s if s.starts_with("ext4") => fs_magic::EXT4_SUPER_MAGIC,
        s if s.starts_with("fat") => fs_magic::MSDOS_SUPER_MAGIC,
        _ => fs_magic::REDOXFS_MAGIC,
    }
}

/// Linux 64-bit `struct statfs` layout (120 bytes on both `x86_64` and
/// `aarch64`, per `statfs(2)`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(C)]
pub struct LinuxStatfs {
    /// Type of filesystem (see [`fs_magic`]).
    pub f_type: i64,
    /// Optimal transfer block size.
    pub f_bsize: i64,
    /// Total data blocks in filesystem.
    pub f_blocks: u64,
    /// Free blocks in filesystem.
    pub f_bfree: u64,
    /// Free blocks available to unprivileged user.
    pub f_bavail: u64,
    /// Total file nodes in filesystem.
    pub f_files: u64,
    /// Free file nodes in filesystem.
    pub f_ffree: u64,
    /// Filesystem ID.
    pub f_fsid: [i32; 2],
    /// Maximum length of filenames.
    pub f_namelen: i64,
    /// Fragment size.
    pub f_frsize: i64,
    /// Mount flags (`ST_*`).
    pub f_flags: i64,
    /// Reserved padding bytes.
    pub f_spare: [i64; 4],
}

const _: () = assert!(core::mem::size_of::<LinuxStatfs>() == 120);

impl LinuxStatfs {
    /// Serializes this `struct statfs` into its exact 120-byte native-endian
    /// ABI layout without `unsafe`.
    #[must_use]
    pub fn to_bytes(&self) -> [u8; 120] {
        let mut out = [0u8; 120];
        let mut put = |off: usize, src: &[u8]| {
            if let Some(dst) = out.get_mut(off..off.saturating_add(src.len())) {
                dst.copy_from_slice(src);
            }
        };
        put(0, &self.f_type.to_ne_bytes());
        put(8, &self.f_bsize.to_ne_bytes());
        put(16, &self.f_blocks.to_ne_bytes());
        put(24, &self.f_bfree.to_ne_bytes());
        put(32, &self.f_bavail.to_ne_bytes());
        put(40, &self.f_files.to_ne_bytes());
        put(48, &self.f_ffree.to_ne_bytes());
        put(56, &self.f_fsid[0].to_ne_bytes());
        put(60, &self.f_fsid[1].to_ne_bytes());
        put(64, &self.f_namelen.to_ne_bytes());
        put(72, &self.f_frsize.to_ne_bytes());
        put(80, &self.f_flags.to_ne_bytes());
        put(88, &self.f_spare[0].to_ne_bytes());
        put(96, &self.f_spare[1].to_ne_bytes());
        put(104, &self.f_spare[2].to_ne_bytes());
        put(112, &self.f_spare[3].to_ne_bytes());
        out
    }
}

/// Converts a Redox `fpath` result (such as `"/scheme/file/usr/bin"` or
/// `"file:/usr/bin"` or `"/scheme/tmp/foo"`) into a canonical POSIX path for
/// Linux `getcwd(2)` / `fchdir(2)` / `/proc/self/fd`.
#[cfg(feature = "alloc")]
pub fn redox_fpath_to_linux(fpath: &str) -> alloc::string::String {
    use alloc::string::String;

    let trimmed = fpath.trim_end_matches('\0');
    if let Some(rest) = trimmed.strip_prefix("/scheme/file") {
        let norm = if rest.is_empty() { "/" } else { rest };
        return normalize_posix_path("/", norm);
    }
    if let Some(rest) = trimmed.strip_prefix("file:") {
        let norm = if rest.is_empty() { "/" } else { rest };
        return normalize_posix_path("/", norm);
    }
    for (scheme, mount) in [
        ("tmp", "tmp"),
        ("run", "run"),
        ("procfs", "proc"),
        ("proc", "proc"),
        ("sysfs", "sys"),
        ("sys", "sys"),
        ("dev", "dev"),
    ] {
        let prefix = alloc::format!("/scheme/{scheme}");
        if let Some(rest) = trimmed.strip_prefix(&prefix) {
            if rest.is_empty() {
                return alloc::format!("/{mount}");
            }
            if rest.starts_with('/') {
                return normalize_posix_path("/", &alloc::format!("/{mount}{rest}"));
            }
        }
        let colon = alloc::format!("{scheme}:");
        if let Some(rest) = trimmed.strip_prefix(&colon) {
            return normalize_posix_path("/", &alloc::format!("/{mount}/{rest}"));
        }
    }
    if trimmed.starts_with('/') {
        normalize_posix_path("/", trimmed)
    } else {
        String::from("/")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn proc_path_parser_handles_global_self_and_pid_entries() {
        assert_eq!(parse_proc_path("/"), Some(ProcPath::Root));
        assert_eq!(parse_proc_path("self"), Some(ProcPath::SelfLink));
        assert_eq!(
            parse_proc_path("thread-self"),
            Some(ProcPath::ThreadSelfLink)
        );
        assert_eq!(parse_proc_path("meminfo"), Some(ProcPath::MemInfo));
        assert_eq!(parse_proc_path("cpuinfo"), Some(ProcPath::CpuInfo));
        assert_eq!(
            parse_proc_path("self/maps"),
            Some(ProcPath::Process {
                pid: None,
                entry: ProcPidEntry::Maps,
            })
        );
        assert_eq!(
            parse_proc_path("42/fd/3"),
            Some(ProcPath::Process {
                pid: Some(42),
                entry: ProcPidEntry::Fd(3),
            })
        );
        assert_eq!(parse_proc_path("notapid/status"), None);
    }

    #[test]
    fn dev_and_sys_classifiers_cover_wayland_and_core_nodes() {
        assert_eq!(classify_dev_path("/null"), Some(DevNode::Null));
        assert_eq!(classify_dev_path("urandom"), Some(DevNode::Random));
        assert_eq!(
            classify_dev_path("dri/renderD128"),
            Some(DevNode::Dri("renderD128"))
        );
        assert_eq!(
            classify_dev_path("input/event0"),
            Some(DevNode::Input("event0"))
        );
        assert_eq!(
            classify_dev_path("shm/wl_shm-1"),
            Some(DevNode::Shm("wl_shm-1"))
        );
        assert_eq!(classify_sys_path("class/drm/card0"), Some(SysDomain::Class));
        assert_eq!(classify_sys_path("bus/pci/devices"), Some(SysDomain::Bus));
        assert_eq!(classify_sys_path("unknown"), None);
    }

    #[test]
    fn mount_router_separates_abi_filesystems_from_rootfs() {
        assert_eq!(
            route_linux_path("/proc/self/status"),
            LinuxMountTarget::Proc("self/status")
        );
        assert_eq!(
            route_linux_path("/sys/class/drm"),
            LinuxMountTarget::Sys("class/drm")
        );
        assert_eq!(
            route_linux_path("/dev/dri/card0"),
            LinuxMountTarget::Dev("dri/card0")
        );
        assert_eq!(
            route_linux_path("/run/user/1000/wayland-0"),
            LinuxMountTarget::Tmpfs {
                mount: "run",
                relative: "user/1000/wayland-0",
            }
        );
        assert_eq!(
            route_linux_path("/lib64/ld-linux-x86-64.so.2"),
            LinuxMountTarget::RootFs("lib64/ld-linux-x86-64.so.2")
        );
        // Must not misroute paths merely sharing a prefix like "/procmail".
        assert_eq!(
            route_linux_path("/procmail/rc"),
            LinuxMountTarget::RootFs("procmail/rc")
        );
    }

    #[cfg(feature = "alloc")]
    #[test]
    fn posix_path_normalization_and_fpath_conversion() {
        assert_eq!(
            normalize_posix_path("/home/user", "docs/../bin/./sh"),
            "/home/user/bin/sh"
        );
        assert_eq!(
            normalize_posix_path("/a/b", "/../../etc//hosts"),
            "/etc/hosts"
        );
        assert_eq!(normalize_posix_path("/", ""), "/");
        assert_eq!(redox_fpath_to_linux("/scheme/file/usr/bin"), "/usr/bin");
        assert_eq!(redox_fpath_to_linux("file:/"), "/");
        assert_eq!(redox_fpath_to_linux("/scheme/tmp/dir"), "/tmp/dir");
        assert_eq!(redox_fpath_to_linux("tmp:foo"), "/tmp/foo");
    }
}
