//! Clean-room `/proc` (`procfs`) virtual filesystem derived from `proc(5)`.
//!
//! Serves system-wide pseudo-files (`/proc/meminfo`, `/proc/cpuinfo`,
//! `/proc/uptime`, `/proc/stat`, `/proc/version`, `/proc/mounts`,
//! `/proc/filesystems`, `/proc/loadavg`, `/proc/sys/kernel/*`) and per-process
//! directories (`/proc/self`, `/proc/thread-self`, `/proc/<pid>/*`) backed by
//! a [`ProcDataSource`]. On Redox/Ferric Oxide, `procfsd` feeds live snapshots
//! from `/scheme/sys/proc` (`ferric-procinfo`), `/scheme/sys/cpu`,
//! `/scheme/sys/uname`, `/scheme/sys/stat`, `/scheme/memory`, and `/scheme`.

use std::collections::BTreeMap;
use std::fmt::Write as _;

use ferric_procinfo::{GrantLine, Process, Provider, Status};
use syscall::data::{Stat, StatVfs};
use syscall::flag::{O_NOFOLLOW, O_STAT, O_SYMLINK};

use crate::vfs::{
    Caller, DirRecord, FsError, HandleId, HandleTable, NodeKind, VirtualFs,
    check_readonly_open_flags, make_stat, normalize_scheme_path, read_slice_at, synthetic_inode,
};

const PROCFS_SALT: u64 = 0x5052_4f43_4653_0001;
const PAGE_SIZE: u64 = 4096;

/// Physical memory totals from `/scheme/memory` (`fstatvfs`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MemoryStats {
    /// Total physical RAM in bytes.
    pub total_bytes: u64,
    /// Free physical RAM in bytes.
    pub free_bytes: u64,
}

/// System-wide kernel data needed by [`ProcFs`] to render `/proc` files.
pub trait ProcDataSource {
    /// Raw text of `/scheme/sys/proc` (if `kernel.sys_proc` is enabled).
    fn read_sys_proc(&mut self) -> Option<String>;

    /// Raw text of `/scheme/sys/cpu`.
    fn read_sys_cpu(&mut self) -> Option<String>;

    /// Raw text of `/scheme/sys/uname`.
    fn read_sys_uname(&mut self) -> Option<String>;

    /// Raw text of `/scheme/sys/stat`.
    fn read_sys_stat(&mut self) -> Option<String>;

    /// Physical memory totals from `/scheme/memory`.
    fn memory_stats(&mut self) -> MemoryStats;

    /// System monotonic uptime in nanoseconds.
    fn uptime_ns(&mut self) -> u64;

    /// List of active scheme names from `/scheme` (used to populate `/proc/mounts`).
    fn active_schemes(&mut self) -> Vec<String>;
}

/// Deterministic in-memory [`ProcDataSource`] for host unit tests and examples.
#[derive(Clone, Debug)]
pub struct MockProcDataSource {
    /// Synthetic `/scheme/sys/proc` payload.
    pub sys_proc: Option<String>,
    /// Synthetic `/scheme/sys/cpu` payload.
    pub sys_cpu: Option<String>,
    /// Synthetic `/scheme/sys/uname` payload.
    pub sys_uname: Option<String>,
    /// Synthetic `/scheme/sys/stat` payload.
    pub sys_stat: Option<String>,
    /// Synthetic memory statistics.
    pub memory: MemoryStats,
    /// Synthetic monotonic uptime in nanoseconds.
    pub uptime_ns: u64,
    /// Synthetic list of mounted scheme names.
    pub schemes: Vec<String>,
}

impl Default for MockProcDataSource {
    fn default() -> Self {
        Self {
            sys_proc: Some(String::from(
                "context 10 pid 42 euid 1000 egid 1000 status runnable cpu 0 running yes active_ns 12000000 sched_ns 250000 name /usr/bin/app\n\
                 memory private 819200 shared 65536 kernel 16384\n\
                 fd 0 scheme kernel:debug number 1\n\
                 fd 3 scheme pipe number 7\n\
                 grant 0x400000 pages 4 provider allocated prot r-x\n\
                 grant 0x600000 pages 2 provider allocated prot rw-\n\
                 image 0x400000 path /usr/bin/app\n\
                 context 11 pid 42 euid 1000 egid 1000 status sleeping cpu 1 running no active_ns 3000000 sched_ns 50000 name /usr/bin/app\n\
                 memory private 819200 shared 65536 kernel 16384\n\
                 context 1 pid 1 euid 0 egid 0 status sleeping cpu 0 running no active_ns 9000000 sched_ns 100000 name /usr/bin/init\n\
                 memory private 262144 shared 0 kernel 16384\n\
                 image 0x200000 path /usr/bin/init\n",
            )),
            sys_cpu: Some(String::from(
                "CPUs: 2\nName: AuthenticAMD\nModel: QEMU Virtual CPU\n",
            )),
            sys_uname: Some(String::from("Redox\n0.9.0\nx86_64\nferric-test\n")),
            sys_stat: Some(String::from(
                "cpu  120 0 45 9800 12\n\
                 cpu0 60 0 20 4900 6\n\
                 cpu1 60 0 25 4900 6\n\
                 IRQs 100 50 50\n\
                 boot_time: 1700000000\n\
                 context_switches: 4321\n\
                 contexts_created: 55\n\
                 contexts_running: 1\n\
                 contexts_blocked: 12\n",
            )),
            memory: MemoryStats {
                total_bytes: 512 * 1024 * 1024,
                free_bytes: 384 * 1024 * 1024,
            },
            uptime_ns: 123_450_000_000,
            schemes: vec![
                String::from("file"),
                String::from("procfs"),
                String::from("sysfs"),
                String::from("dev"),
                String::from("tmp"),
                String::from("run"),
                String::from("ext4-linux"),
            ],
        }
    }
}

impl ProcDataSource for MockProcDataSource {
    fn read_sys_proc(&mut self) -> Option<String> {
        self.sys_proc.clone()
    }

    fn read_sys_cpu(&mut self) -> Option<String> {
        self.sys_cpu.clone()
    }

    fn read_sys_uname(&mut self) -> Option<String> {
        self.sys_uname.clone()
    }

    fn read_sys_stat(&mut self) -> Option<String> {
        self.sys_stat.clone()
    }

    fn memory_stats(&mut self) -> MemoryStats {
        self.memory
    }

    fn uptime_ns(&mut self) -> u64 {
        self.uptime_ns
    }

    fn active_schemes(&mut self) -> Vec<String> {
        self.schemes.clone()
    }
}

/// Grouped thread-group view aggregated from `ferric_procinfo::Process` records.
#[derive(Clone, Debug)]
struct ProcessGroup {
    pid: u64,
    euid: u32,
    egid: u32,
    name: String,
    exe: String,
    status: Status,
    active_ns: u64,
    sched_ns: u64,
    private_bytes: u64,
    shared_bytes: u64,
    thread_ids: Vec<u32>,
    fds: Vec<(u64, String, u64)>,
    grants: Vec<GrantLine>,
    images: Vec<(u64, String)>,
}

/// Snapshot of one open handle inside [`ProcFs`].
#[derive(Clone, Debug)]
struct ProcHandle {
    path: String,
    kind: NodeKind,
    perm: u16,
    uid: u32,
    gid: u32,
    data: Vec<u8>,
    entries: Vec<DirRecord>,
}

/// In-memory `/proc` virtual filesystem served by `procfsd`.
pub struct ProcFs<D: ProcDataSource> {
    source: D,
    handles: HandleTable<ProcHandle>,
}

impl<D: ProcDataSource> ProcFs<D> {
    /// Creates a new [`ProcFs`] backed by `source`.
    #[must_use]
    pub fn new(source: D) -> Self {
        Self {
            source,
            handles: HandleTable::new(),
        }
    }

    /// Borrows the underlying data source.
    #[must_use]
    pub fn source(&self) -> &D {
        &self.source
    }

    /// Mutably borrows the underlying data source.
    pub fn source_mut(&mut self) -> &mut D {
        &mut self.source
    }

    fn collect_groups(&mut self) -> BTreeMap<u64, ProcessGroup> {
        let Some(raw) = self.source.read_sys_proc() else {
            return BTreeMap::new();
        };
        let Ok(procs) = ferric_procinfo::processes(&raw) else {
            return BTreeMap::new();
        };
        group_processes(&procs)
    }

    fn insert_file(
        &mut self,
        path: String,
        perm: u16,
        uid: u32,
        gid: u32,
        data: Vec<u8>,
    ) -> HandleId {
        self.handles.insert(ProcHandle {
            path,
            kind: NodeKind::Regular,
            perm,
            uid,
            gid,
            data,
            entries: Vec::new(),
        })
    }

    fn insert_dir(
        &mut self,
        path: String,
        perm: u16,
        uid: u32,
        gid: u32,
        entries: Vec<DirRecord>,
    ) -> HandleId {
        self.handles.insert(ProcHandle {
            path,
            kind: NodeKind::Directory,
            perm,
            uid,
            gid,
            data: Vec::new(),
            entries,
        })
    }

    fn insert_symlink(&mut self, path: String, uid: u32, gid: u32, target: String) -> HandleId {
        self.handles.insert(ProcHandle {
            path,
            kind: NodeKind::Symlink,
            perm: 0o777,
            uid,
            gid,
            data: target.into_bytes(),
            entries: Vec::new(),
        })
    }

    fn open_root_dir(&mut self, flags: usize, raw_path: &str) -> Result<HandleId, FsError> {
        check_readonly_open_flags(NodeKind::Directory, flags, raw_path)?;
        let groups = self.collect_groups();
        let mut entries = vec![
            dir_rec("/self", "self", NodeKind::Symlink),
            dir_rec("/thread-self", "thread-self", NodeKind::Symlink),
            dir_rec("/cpuinfo", "cpuinfo", NodeKind::Regular),
            dir_rec("/filesystems", "filesystems", NodeKind::Regular),
            dir_rec("/loadavg", "loadavg", NodeKind::Regular),
            dir_rec("/meminfo", "meminfo", NodeKind::Regular),
            dir_rec("/mounts", "mounts", NodeKind::Regular),
            dir_rec("/stat", "stat", NodeKind::Regular),
            dir_rec("/sys", "sys", NodeKind::Directory),
            dir_rec("/uptime", "uptime", NodeKind::Regular),
            dir_rec("/version", "version", NodeKind::Regular),
        ];
        for pid in groups.keys() {
            let name = pid.to_string();
            let p = format!("/{name}");
            entries.push(dir_rec(&p, &name, NodeKind::Directory));
        }
        Ok(self.insert_dir(String::from("/"), 0o555, 0, 0, entries))
    }

    fn open_sys_kernel(
        &mut self,
        rest: &[&str],
        flags: usize,
        raw_path: &str,
    ) -> Result<HandleId, FsError> {
        match rest {
            [] => {
                check_readonly_open_flags(NodeKind::Directory, flags, raw_path)?;
                let entries = vec![dir_rec("/sys/kernel", "kernel", NodeKind::Directory)];
                Ok(self.insert_dir(String::from("/sys"), 0o555, 0, 0, entries))
            }
            ["kernel"] => {
                check_readonly_open_flags(NodeKind::Directory, flags, raw_path)?;
                let entries = vec![
                    dir_rec("/sys/kernel/hostname", "hostname", NodeKind::Regular),
                    dir_rec("/sys/kernel/osrelease", "osrelease", NodeKind::Regular),
                    dir_rec("/sys/kernel/ostype", "ostype", NodeKind::Regular),
                    dir_rec("/sys/kernel/pid_max", "pid_max", NodeKind::Regular),
                    dir_rec("/sys/kernel/threads-max", "threads-max", NodeKind::Regular),
                ];
                Ok(self.insert_dir(String::from("/sys/kernel"), 0o555, 0, 0, entries))
            }
            ["kernel", leaf] => {
                check_readonly_open_flags(NodeKind::Regular, flags, raw_path)?;
                let content = match *leaf {
                    "hostname" => "ferric\n",
                    "osrelease" => "6.12.0-ferric\n",
                    "ostype" => "Linux\n",
                    "pid_max" => "4194304\n",
                    "threads-max" => "65536\n",
                    _ => return Err(FsError::NotFound),
                };
                Ok(self.insert_file(
                    format!("/sys/kernel/{leaf}"),
                    0o444,
                    0,
                    0,
                    content.as_bytes().to_vec(),
                ))
            }
            _ => Err(FsError::NotFound),
        }
    }

    fn open_pid_path(
        &mut self,
        pid: u64,
        rest: &[&str],
        flags: usize,
        raw_path: &str,
        caller: Caller,
    ) -> Result<HandleId, FsError> {
        let groups = self.collect_groups();
        let group = groups.get(&pid).ok_or(FsError::NotFound)?;
        let can_inspect = caller.uid == 0 || caller.uid == group.euid || caller.pid as u64 == pid;

        match rest {
            [] => {
                check_readonly_open_flags(NodeKind::Directory, flags, raw_path)?;
                let base = format!("/{pid}");
                let entries = vec![
                    dir_rec(&format!("{base}/cmdline"), "cmdline", NodeKind::Regular),
                    dir_rec(&format!("{base}/comm"), "comm", NodeKind::Regular),
                    dir_rec(&format!("{base}/cwd"), "cwd", NodeKind::Symlink),
                    dir_rec(&format!("{base}/exe"), "exe", NodeKind::Symlink),
                    dir_rec(&format!("{base}/fd"), "fd", NodeKind::Directory),
                    dir_rec(&format!("{base}/fdinfo"), "fdinfo", NodeKind::Directory),
                    dir_rec(&format!("{base}/limits"), "limits", NodeKind::Regular),
                    dir_rec(&format!("{base}/maps"), "maps", NodeKind::Regular),
                    dir_rec(&format!("{base}/mounts"), "mounts", NodeKind::Regular),
                    dir_rec(&format!("{base}/root"), "root", NodeKind::Symlink),
                    dir_rec(&format!("{base}/stat"), "stat", NodeKind::Regular),
                    dir_rec(&format!("{base}/status"), "status", NodeKind::Regular),
                    dir_rec(&format!("{base}/task"), "task", NodeKind::Directory),
                ];
                Ok(self.insert_dir(base, 0o555, group.euid, group.egid, entries))
            }
            ["status"] => {
                check_readonly_open_flags(NodeKind::Regular, flags, raw_path)?;
                let body = format_pid_status(group);
                Ok(self.insert_file(
                    format!("/{pid}/status"),
                    0o444,
                    group.euid,
                    group.egid,
                    body.into_bytes(),
                ))
            }
            ["stat"] => {
                check_readonly_open_flags(NodeKind::Regular, flags, raw_path)?;
                let body = format_pid_stat(group);
                Ok(self.insert_file(
                    format!("/{pid}/stat"),
                    0o444,
                    group.euid,
                    group.egid,
                    body.into_bytes(),
                ))
            }
            ["comm"] => {
                check_readonly_open_flags(NodeKind::Regular, flags, raw_path)?;
                let body = format!("{}\n", short_comm(&group.name));
                Ok(self.insert_file(
                    format!("/{pid}/comm"),
                    0o444,
                    group.euid,
                    group.egid,
                    body.into_bytes(),
                ))
            }
            ["cmdline"] => {
                if !can_inspect {
                    return Err(FsError::PermissionDenied);
                }
                check_readonly_open_flags(NodeKind::Regular, flags, raw_path)?;
                let mut bytes = group.name.as_bytes().to_vec();
                if !bytes.is_empty() {
                    bytes.push(0);
                }
                Ok(self.insert_file(
                    format!("/{pid}/cmdline"),
                    0o444,
                    group.euid,
                    group.egid,
                    bytes,
                ))
            }
            ["maps"] => {
                if !can_inspect {
                    return Err(FsError::PermissionDenied);
                }
                check_readonly_open_flags(NodeKind::Regular, flags, raw_path)?;
                let body = format_pid_maps(group);
                Ok(self.insert_file(
                    format!("/{pid}/maps"),
                    0o400,
                    group.euid,
                    group.egid,
                    body.into_bytes(),
                ))
            }
            ["limits"] => {
                check_readonly_open_flags(NodeKind::Regular, flags, raw_path)?;
                Ok(self.insert_file(
                    format!("/{pid}/limits"),
                    0o444,
                    group.euid,
                    group.egid,
                    format_pid_limits().into_bytes(),
                ))
            }
            ["mounts"] => {
                check_readonly_open_flags(NodeKind::Regular, flags, raw_path)?;
                let schemes = self.source.active_schemes();
                let body = format_mounts(&schemes);
                Ok(self.insert_file(
                    format!("/{pid}/mounts"),
                    0o444,
                    group.euid,
                    group.egid,
                    body.into_bytes(),
                ))
            }
            ["exe"] => {
                if !can_inspect {
                    return Err(FsError::PermissionDenied);
                }
                check_readonly_open_flags(NodeKind::Symlink, flags, raw_path)?;
                Ok(self.insert_symlink(
                    format!("/{pid}/exe"),
                    group.euid,
                    group.egid,
                    group.exe.clone(),
                ))
            }
            ["cwd"] => {
                if !can_inspect {
                    return Err(FsError::PermissionDenied);
                }
                check_readonly_open_flags(NodeKind::Symlink, flags, raw_path)?;
                Ok(self.insert_symlink(
                    format!("/{pid}/cwd"),
                    group.euid,
                    group.egid,
                    String::from("/"),
                ))
            }
            ["root"] => {
                if !can_inspect {
                    return Err(FsError::PermissionDenied);
                }
                check_readonly_open_flags(NodeKind::Symlink, flags, raw_path)?;
                Ok(self.insert_symlink(
                    format!("/{pid}/root"),
                    group.euid,
                    group.egid,
                    String::from("/"),
                ))
            }
            ["fd"] => {
                if !can_inspect {
                    return Err(FsError::PermissionDenied);
                }
                check_readonly_open_flags(NodeKind::Directory, flags, raw_path)?;
                let entries = group
                    .fds
                    .iter()
                    .map(|(fd, _, _)| {
                        let name = fd.to_string();
                        dir_rec(&format!("/{pid}/fd/{name}"), &name, NodeKind::Symlink)
                    })
                    .collect();
                Ok(self.insert_dir(format!("/{pid}/fd"), 0o500, group.euid, group.egid, entries))
            }
            ["fd", fd_str] => {
                if !can_inspect {
                    return Err(FsError::PermissionDenied);
                }
                let fd_num = fd_str.parse::<u64>().map_err(|_| FsError::NotFound)?;
                let (_, scheme, handle) = group
                    .fds
                    .iter()
                    .find(|(fd, _, _)| *fd == fd_num)
                    .ok_or(FsError::NotFound)?;
                check_readonly_open_flags(NodeKind::Symlink, flags, raw_path)?;
                let target = format_fd_target(scheme, *handle);
                Ok(self.insert_symlink(
                    format!("/{pid}/fd/{fd_num}"),
                    group.euid,
                    group.egid,
                    target,
                ))
            }
            ["fdinfo"] => {
                if !can_inspect {
                    return Err(FsError::PermissionDenied);
                }
                check_readonly_open_flags(NodeKind::Directory, flags, raw_path)?;
                let entries = group
                    .fds
                    .iter()
                    .map(|(fd, _, _)| {
                        let name = fd.to_string();
                        dir_rec(&format!("/{pid}/fdinfo/{name}"), &name, NodeKind::Regular)
                    })
                    .collect();
                Ok(self.insert_dir(
                    format!("/{pid}/fdinfo"),
                    0o500,
                    group.euid,
                    group.egid,
                    entries,
                ))
            }
            ["fdinfo", fd_str] => {
                if !can_inspect {
                    return Err(FsError::PermissionDenied);
                }
                let fd_num = fd_str.parse::<u64>().map_err(|_| FsError::NotFound)?;
                let (_, scheme, handle) = group
                    .fds
                    .iter()
                    .find(|(fd, _, _)| *fd == fd_num)
                    .ok_or(FsError::NotFound)?;
                check_readonly_open_flags(NodeKind::Regular, flags, raw_path)?;
                let body = format!(
                    "pos:\t0\nflags:\t00\nmnt_id:\t0\nscheme:\t{scheme}\nhandle:\t{handle}\n"
                );
                Ok(self.insert_file(
                    format!("/{pid}/fdinfo/{fd_num}"),
                    0o400,
                    group.euid,
                    group.egid,
                    body.into_bytes(),
                ))
            }
            ["task"] => {
                check_readonly_open_flags(NodeKind::Directory, flags, raw_path)?;
                let entries = group
                    .thread_ids
                    .iter()
                    .map(|tid| {
                        let name = tid.to_string();
                        dir_rec(&format!("/{pid}/task/{name}"), &name, NodeKind::Directory)
                    })
                    .collect();
                Ok(self.insert_dir(
                    format!("/{pid}/task"),
                    0o555,
                    group.euid,
                    group.egid,
                    entries,
                ))
            }
            ["task", tid_str, task_rest @ ..] => {
                let tid = tid_str.parse::<u32>().map_err(|_| FsError::NotFound)?;
                if !group.thread_ids.contains(&tid) {
                    return Err(FsError::NotFound);
                }
                match task_rest {
                    [] => {
                        check_readonly_open_flags(NodeKind::Directory, flags, raw_path)?;
                        let base = format!("/{pid}/task/{tid}");
                        let entries = vec![
                            dir_rec(&format!("{base}/comm"), "comm", NodeKind::Regular),
                            dir_rec(&format!("{base}/stat"), "stat", NodeKind::Regular),
                            dir_rec(&format!("{base}/status"), "status", NodeKind::Regular),
                        ];
                        Ok(self.insert_dir(base, 0o555, group.euid, group.egid, entries))
                    }
                    ["comm"] => {
                        check_readonly_open_flags(NodeKind::Regular, flags, raw_path)?;
                        Ok(self.insert_file(
                            format!("/{pid}/task/{tid}/comm"),
                            0o444,
                            group.euid,
                            group.egid,
                            format!("{}\n", short_comm(&group.name)).into_bytes(),
                        ))
                    }
                    ["status"] => {
                        check_readonly_open_flags(NodeKind::Regular, flags, raw_path)?;
                        Ok(self.insert_file(
                            format!("/{pid}/task/{tid}/status"),
                            0o444,
                            group.euid,
                            group.egid,
                            format_task_status(group, u64::from(tid)).into_bytes(),
                        ))
                    }
                    ["stat"] => {
                        check_readonly_open_flags(NodeKind::Regular, flags, raw_path)?;
                        Ok(self.insert_file(
                            format!("/{pid}/task/{tid}/stat"),
                            0o444,
                            group.euid,
                            group.egid,
                            format_pid_stat(group).into_bytes(),
                        ))
                    }
                    _ => Err(FsError::NotFound),
                }
            }
            _ => Err(FsError::NotFound),
        }
    }
}

impl<D: ProcDataSource> VirtualFs for ProcFs<D> {
    fn scheme_name(&self) -> &str {
        "procfs"
    }

    fn open_root(&mut self) -> Result<HandleId, FsError> {
        self.open_root_dir(0, "/")
    }

    fn open(&mut self, path: &str, flags: usize, caller: Caller) -> Result<HandleId, FsError> {
        let norm = normalize_scheme_path(path)?;
        if norm == "/" {
            return self.open_root_dir(flags, path);
        }
        let segs: Vec<&str> = norm.trim_start_matches('/').split('/').collect();
        match segs.as_slice() {
            ["self"] => {
                let is_symlink_open = (flags & O_SYMLINK) != 0
                    || ((flags & O_STAT) != 0 && (flags & O_NOFOLLOW) != 0);
                if is_symlink_open {
                    return Ok(self.insert_symlink(
                        String::from("/self"),
                        0,
                        0,
                        caller.pid.to_string(),
                    ));
                }
                if (flags & O_NOFOLLOW) != 0 {
                    return Err(FsError::SymlinkLoop);
                }
                self.open_pid_path(caller.pid as u64, &[], flags, path, caller)
            }
            ["self", rest @ ..] => self.open_pid_path(caller.pid as u64, rest, flags, path, caller),
            ["thread-self"] => {
                let is_symlink_open = (flags & O_SYMLINK) != 0
                    || ((flags & O_STAT) != 0 && (flags & O_NOFOLLOW) != 0);
                let target = format!("{}/task/{}", caller.pid, caller.tid);
                if is_symlink_open {
                    return Ok(self.insert_symlink(String::from("/thread-self"), 0, 0, target));
                }
                if (flags & O_NOFOLLOW) != 0 {
                    return Err(FsError::SymlinkLoop);
                }
                let tid_str = caller.tid.to_string();
                self.open_pid_path(caller.pid as u64, &["task", &tid_str], flags, path, caller)
            }
            ["thread-self", rest @ ..] => {
                let tid_str = caller.tid.to_string();
                let mut segs: Vec<&str> = Vec::with_capacity(rest.len().saturating_add(2));
                segs.push("task");
                segs.push(&tid_str);
                segs.extend_from_slice(rest);
                self.open_pid_path(caller.pid as u64, &segs, flags, path, caller)
            }
            ["meminfo"] => {
                check_readonly_open_flags(NodeKind::Regular, flags, path)?;
                let mem = self.source.memory_stats();
                Ok(self.insert_file(
                    String::from("/meminfo"),
                    0o444,
                    0,
                    0,
                    format_meminfo(mem).into_bytes(),
                ))
            }
            ["cpuinfo"] => {
                check_readonly_open_flags(NodeKind::Regular, flags, path)?;
                let raw = self.source.read_sys_cpu().unwrap_or_default();
                Ok(self.insert_file(
                    String::from("/cpuinfo"),
                    0o444,
                    0,
                    0,
                    format_cpuinfo(&raw).into_bytes(),
                ))
            }
            ["uptime"] => {
                check_readonly_open_flags(NodeKind::Regular, flags, path)?;
                let ns = self.source.uptime_ns();
                Ok(self.insert_file(
                    String::from("/uptime"),
                    0o444,
                    0,
                    0,
                    format_uptime(ns).into_bytes(),
                ))
            }
            ["stat"] => {
                check_readonly_open_flags(NodeKind::Regular, flags, path)?;
                let raw = self.source.read_sys_stat().unwrap_or_default();
                Ok(self.insert_file(
                    String::from("/stat"),
                    0o444,
                    0,
                    0,
                    format_proc_stat(&raw).into_bytes(),
                ))
            }
            ["version"] => {
                check_readonly_open_flags(NodeKind::Regular, flags, path)?;
                let raw = self.source.read_sys_uname().unwrap_or_default();
                Ok(self.insert_file(
                    String::from("/version"),
                    0o444,
                    0,
                    0,
                    format_version(&raw).into_bytes(),
                ))
            }
            ["mounts"] => {
                check_readonly_open_flags(NodeKind::Regular, flags, path)?;
                let schemes = self.source.active_schemes();
                Ok(self.insert_file(
                    String::from("/mounts"),
                    0o444,
                    0,
                    0,
                    format_mounts(&schemes).into_bytes(),
                ))
            }
            ["filesystems"] => {
                check_readonly_open_flags(NodeKind::Regular, flags, path)?;
                Ok(self.insert_file(
                    String::from("/filesystems"),
                    0o444,
                    0,
                    0,
                    b"nodev\tproc\nnodev\tsysfs\nnodev\tdevtmpfs\nnodev\ttmpfs\n\tredoxfs\n\text4\n\tvfat\n".to_vec(),
                ))
            }
            ["loadavg"] => {
                check_readonly_open_flags(NodeKind::Regular, flags, path)?;
                let groups = self.collect_groups();
                let total_threads: usize = groups.values().map(|g| g.thread_ids.len().max(1)).sum();
                let runnable = groups
                    .values()
                    .filter(|g| g.status == Status::Runnable)
                    .count()
                    .max(1);
                let last_pid = groups.keys().next_back().copied().unwrap_or(1);
                let body = format!("0.00 0.00 0.00 {runnable}/{total_threads} {last_pid}\n");
                Ok(self.insert_file(String::from("/loadavg"), 0o444, 0, 0, body.into_bytes()))
            }
            ["sys", rest @ ..] => self.open_sys_kernel(rest, flags, path),
            [pid_str, rest @ ..] => {
                let pid = pid_str.parse::<u64>().map_err(|_| FsError::NotFound)?;
                self.open_pid_path(pid, rest, flags, path, caller)
            }
            [] => self.open_root_dir(flags, path),
        }
    }

    fn close(&mut self, id: HandleId) {
        let _ = self.handles.remove(id);
    }

    fn read(&mut self, id: HandleId, offset: u64, buf: &mut [u8]) -> Result<usize, FsError> {
        let h = self.handles.get(id)?;
        if h.kind == NodeKind::Directory {
            return Err(FsError::IsDirectory);
        }
        Ok(read_slice_at(&h.data, offset, buf))
    }

    fn write(&mut self, id: HandleId, _offset: u64, _buf: &[u8]) -> Result<usize, FsError> {
        let _ = self.handles.get(id)?;
        Err(FsError::ReadOnly)
    }

    fn path(&self, id: HandleId) -> Result<&str, FsError> {
        Ok(&self.handles.get(id)?.path)
    }

    fn stat(&self, id: HandleId) -> Result<Stat, FsError> {
        let h = self.handles.get(id)?;
        let ino = synthetic_inode(PROCFS_SALT, &h.path);
        let size = if h.kind == NodeKind::Directory {
            0
        } else {
            h.data.len() as u64
        };
        Ok(make_stat(ino, h.kind, h.perm, h.uid, h.gid, size))
    }

    fn statvfs(&self, id: HandleId) -> Result<StatVfs, FsError> {
        let _ = self.handles.get(id)?;
        Ok(StatVfs {
            f_bsize: PAGE_SIZE as u32,
            f_blocks: 0,
            f_bfree: 0,
            f_bavail: 0,
        })
    }

    fn entries(&self, id: HandleId) -> Result<Vec<DirRecord>, FsError> {
        let h = self.handles.get(id)?;
        if h.kind != NodeKind::Directory {
            return Err(FsError::NotDirectory);
        }
        Ok(h.entries.clone())
    }
}

fn dir_rec(full_path: &str, name: &str, kind: NodeKind) -> DirRecord {
    DirRecord {
        ino: synthetic_inode(PROCFS_SALT, full_path),
        name: name.to_owned(),
        kind,
    }
}

fn group_processes(procs: &[Process<'_>]) -> BTreeMap<u64, ProcessGroup> {
    let mut map: BTreeMap<u64, ProcessGroup> = BTreeMap::new();
    for p in procs {
        let pid = p.context.pid;
        if pid == 0 {
            continue;
        }
        let raw_name = p.context.name.0.trim();
        let exe = p
            .images
            .first()
            .map(|img| img.path.0.to_owned())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| {
                if raw_name.starts_with('/') {
                    raw_name.to_owned()
                } else {
                    format!("/{raw_name}")
                }
            });
        let entry = map.entry(pid).or_insert_with(|| ProcessGroup {
            pid,
            euid: p.context.euid,
            egid: p.context.egid,
            name: raw_name.to_owned(),
            exe,
            status: p.context.status,
            active_ns: 0,
            sched_ns: 0,
            private_bytes: p.memory.map_or(0, |m| m.private),
            shared_bytes: p.memory.map_or(0, |m| m.shared),
            thread_ids: Vec::new(),
            fds: p
                .fds
                .iter()
                .map(|fd| (fd.fd, fd.scheme.to_string(), fd.number))
                .collect(),
            grants: p.grants.clone(),
            images: p
                .images
                .iter()
                .map(|img| (img.base, img.path.0.to_owned()))
                .collect(),
        });
        entry.thread_ids.push(p.context.id);
        entry.active_ns = entry.active_ns.saturating_add(p.context.active_ns);
        entry.sched_ns = entry.sched_ns.saturating_add(p.context.sched_ns);
        if p.context.status == Status::Runnable {
            entry.status = Status::Runnable;
        }
    }
    map
}

fn short_comm(name: &str) -> &str {
    let base = name.rsplit('/').next().unwrap_or(name);
    let end = base.floor_char_boundary(base.len().min(15));
    &base[..end]
}

fn status_code_and_label(status: Status) -> (char, &'static str) {
    match status {
        Status::Runnable => ('R', "R (running)"),
        Status::Sleeping => ('S', "S (sleeping)"),
        Status::Blocked => ('D', "D (disk sleep)"),
        Status::Dead => ('Z', "Z (zombie)"),
        _ => ('S', "S (sleeping)"),
    }
}

fn format_pid_status(g: &ProcessGroup) -> String {
    format_task_status(g, g.pid)
}

fn format_task_status(g: &ProcessGroup, task_tid: u64) -> String {
    let (_, state_str) = status_code_and_label(g.status);
    let vm_size_kb = g.private_bytes.saturating_add(g.shared_bytes) / 1024;
    let vm_rss_kb = vm_size_kb;
    let vm_data_kb = g.private_bytes / 1024;
    let threads = g.thread_ids.len().max(1);
    format!(
        "Name:\t{}\n\
         Umask:\t0022\n\
         State:\t{state_str}\n\
         Tgid:\t{}\n\
         Pid:\t{}\n\
         PPid:\t1\n\
         Uid:\t{u}\t{u}\t{u}\t{u}\n\
         Gid:\t{gid}\t{gid}\t{gid}\t{gid}\n\
         Threads:\t{threads}\n\
         VmSize:\t{vm_size_kb:8} kB\n\
         VmRSS:\t{vm_rss_kb:8} kB\n\
         VmData:\t{vm_data_kb:8} kB\n\
         SigPnd:\t0000000000000000\n\
         SigBlk:\t0000000000000000\n\
         SigIgn:\t0000000000000000\n\
         SigCgt:\t0000000000000000\n",
        short_comm(&g.name),
        g.pid,
        task_tid,
        u = g.euid,
        gid = g.egid,
    )
}

fn format_pid_stat(g: &ProcessGroup) -> String {
    let (state_ch, _) = status_code_and_label(g.status);
    let utime_ticks = g.active_ns / 10_000_000;
    let stime_ticks = g.sched_ns / 10_000_000;
    let threads = g.thread_ids.len().max(1);
    let vsize = g.private_bytes.saturating_add(g.shared_bytes);
    let rss_pages = vsize / PAGE_SIZE;
    // Standard 52-field Linux `/proc/<pid>/stat` format (`proc(5)`).
    format!(
        "{pid} ({comm}) {state_ch} 1 {pid} {pid} 0 -1 0 0 0 0 0 {utime_ticks} {stime_ticks} 0 0 20 0 {threads} 0 0 {vsize} {rss_pages} 18446744073709551615 0 0 0 0 0 0 0 0 0 0 0 0 17 0 0 0 0 0 0 0 0 0 0 0 0 0 0\n",
        pid = g.pid,
        comm = short_comm(&g.name),
    )
}

fn format_pid_maps(g: &ProcessGroup) -> String {
    let mut out = String::new();
    for grant in &g.grants {
        let start = grant.base;
        let end = start.saturating_add(grant.pages.saturating_mul(PAGE_SIZE));
        let r = if grant.prot.read { 'r' } else { '-' };
        let w = if grant.prot.write { 'w' } else { '-' };
        let x = if grant.prot.execute { 'x' } else { '-' };
        let s = match grant.provider {
            Provider::AllocatedShared | Provider::External | Provider::FmapBorrowed => 's',
            _ => 'p',
        };
        let label = g
            .images
            .iter()
            .rev()
            .find(|(bias, _)| *bias <= start && start.saturating_sub(*bias) < 0x1000_0000)
            .map(|(_, path)| path.as_str())
            .unwrap_or("");
        if label.is_empty() {
            let _ = writeln!(out, "{start:012x}-{end:012x} {r}{w}{x}{s} 00000000 00:00 0");
        } else {
            let _ = writeln!(
                out,
                "{start:012x}-{end:012x} {r}{w}{x}{s} 00000000 00:00 0          {label}"
            );
        }
    }
    out
}

fn format_pid_limits() -> String {
    String::from(
        "Limit                     Soft Limit           Hard Limit           Units     \n\
         Max stack size            8388608              unlimited            bytes     \n\
         Max open files            1024                 65536                files     \n\
         Max address space         unlimited            unlimited            bytes     \n",
    )
}

fn format_fd_target(scheme: &str, handle: u64) -> String {
    match scheme {
        "pipe" => format!("pipe:[{handle}]"),
        "null" => String::from("/dev/null"),
        "zero" => String::from("/dev/zero"),
        "rand" => String::from("/dev/urandom"),
        other => format!("anon_inode:[{other}:{handle}]"),
    }
}

/// Formats Linux `/proc/meminfo` from physical memory byte totals.
#[must_use]
pub fn format_meminfo(mem: MemoryStats) -> String {
    let total_kb = mem.total_bytes / 1024;
    let free_kb = mem.free_bytes / 1024;
    let avail_kb = free_kb;
    format!(
        "MemTotal:       {total_kb:8} kB\n\
         MemFree:        {free_kb:8} kB\n\
         MemAvailable:   {avail_kb:8} kB\n\
         Buffers:               0 kB\n\
         Cached:                0 kB\n\
         SwapTotal:             0 kB\n\
         SwapFree:              0 kB\n"
    )
}

/// Parses `/scheme/sys/cpu` into Linux `/proc/cpuinfo` blocks.
#[must_use]
pub fn format_cpuinfo(raw_sys_cpu: &str) -> String {
    let mut cpu_count: usize = 1;
    let mut vendor = "FerricOxide";
    let mut model = "Ferric Virtual CPU";
    for line in raw_sys_cpu.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("CPUs:") {
            if let Ok(n) = rest.trim().parse::<usize>() {
                cpu_count = n.max(1);
            }
        } else if let Some(rest) = trimmed.strip_prefix("Name:") {
            let v = rest.trim();
            if !v.is_empty() {
                vendor = v;
            }
        } else if let Some(rest) = trimmed.strip_prefix("Model:") {
            let m = rest.trim();
            if !m.is_empty() {
                model = m;
            }
        }
    }
    let mut out = String::new();
    for cpu in 0..cpu_count {
        let _ = write!(
            out,
            "processor\t: {cpu}\n\
             vendor_id\t: {vendor}\n\
             model name\t: {model}\n\
             cpu MHz\t\t: 2000.000\n\
             cache size\t: 4096 KB\n\
             siblings\t: {cpu_count}\n\
             cpu cores\t: {cpu_count}\n\n"
        );
    }
    out
}

/// Formats Linux `/proc/uptime` from monotonic nanoseconds.
#[must_use]
pub fn format_uptime(uptime_ns: u64) -> String {
    let secs = uptime_ns / 1_000_000_000;
    let centis = (uptime_ns % 1_000_000_000) / 10_000_000;
    format!("{secs}.{centis:02} {secs}.{centis:02}\n")
}

/// Translates `/scheme/sys/stat` into Linux `/proc/stat`.
#[must_use]
pub fn format_proc_stat(raw_sys_stat: &str) -> String {
    let mut out = String::new();
    let mut ctxt: u64 = 0;
    let mut btime: u64 = 0;
    let mut processes: u64 = 1;
    let mut procs_running: u64 = 1;
    let mut procs_blocked: u64 = 0;
    let mut saw_cpu = false;

    for line in raw_sys_stat.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("cpu") {
            saw_cpu = true;
            // Pad 5-field Redox cpu lines to 10 Linux fields.
            let parts: Vec<&str> = trimmed.split_whitespace().collect();
            if parts.len() >= 6 {
                let label = parts[0];
                let sep = if label == "cpu" { "  " } else { " " };
                let _ = writeln!(
                    out,
                    "{label}{sep}{} {} {} {} 0 {} 0 0 0 0",
                    parts[1], parts[2], parts[3], parts[4], parts[5]
                );
            }
        } else if let Some(v) = trimmed.strip_prefix("context_switches:") {
            ctxt = v.trim().parse().unwrap_or(0);
        } else if let Some(v) = trimmed.strip_prefix("boot_time:") {
            btime = v.trim().parse().unwrap_or(0);
        } else if let Some(v) = trimmed.strip_prefix("contexts_created:") {
            processes = v.trim().parse().unwrap_or(1);
        } else if let Some(v) = trimmed.strip_prefix("contexts_running:") {
            procs_running = v.trim().parse().unwrap_or(1);
        } else if let Some(v) = trimmed.strip_prefix("contexts_blocked:") {
            procs_blocked = v.trim().parse().unwrap_or(0);
        }
    }

    if !saw_cpu {
        out.push_str("cpu  0 0 0 0 0 0 0 0 0 0\ncpu0 0 0 0 0 0 0 0 0 0 0\n");
    }
    let _ = write!(
        out,
        "intr 0\n\
         ctxt {ctxt}\n\
         btime {btime}\n\
         processes {processes}\n\
         procs_running {procs_running}\n\
         procs_blocked {procs_blocked}\n"
    );
    out
}

/// Formats Linux `/proc/version` incorporating `/scheme/sys/uname`.
#[must_use]
pub fn format_version(raw_sys_uname: &str) -> String {
    let mut lines = raw_sys_uname.lines();
    let _sys = lines.next().unwrap_or("Ferric");
    let ver = lines.next().unwrap_or("0.1.0").trim();
    let arch = lines.next().unwrap_or("x86_64").trim();
    format!("Linux version 6.12.0-ferric (ferric-oxide {ver} {arch}) #1 SMP PREEMPT_DYNAMIC\n")
}

/// Formats Linux `/proc/mounts` from active Redox scheme names.
#[must_use]
pub fn format_mounts(schemes: &[String]) -> String {
    let mut out = String::from(
        "redoxfs / redoxfs rw,relatime 0 0\n\
         proc /proc proc rw,nosuid,nodev,noexec,relatime 0 0\n\
         sysfs /sys sysfs rw,nosuid,nodev,noexec,relatime 0 0\n\
         devtmpfs /dev devtmpfs rw,nosuid,relatime 0 0\n\
         tmpfs /tmp tmpfs rw,nosuid,nodev 0 0\n\
         tmpfs /run tmpfs rw,nosuid,nodev 0 0\n",
    );
    for scheme in schemes {
        if scheme.starts_with("ext4") {
            let _ = writeln!(
                out,
                "/scheme/{scheme} /scheme/{scheme} ext4 ro,relatime 0 0"
            );
        } else if scheme.starts_with("fat") {
            let _ = writeln!(
                out,
                "/scheme/{scheme} /scheme/{scheme} vfat ro,relatime 0 0"
            );
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use syscall::flag::{O_DIRECTORY, O_RDONLY, O_WRONLY};

    fn read_all<D: ProcDataSource>(fs: &mut ProcFs<D>, id: HandleId) -> String {
        let mut out = Vec::new();
        let mut buf = [0u8; 256];
        let mut off = 0u64;
        loop {
            let n = fs.read(id, off, &mut buf).expect("read");
            if n == 0 {
                break;
            }
            out.extend_from_slice(&buf[..n]);
            off += n as u64;
        }
        String::from_utf8(out).expect("utf8")
    }

    #[test]
    fn root_lists_static_and_pid_entries() {
        let mut fs = ProcFs::new(MockProcDataSource::default());
        let root = fs
            .open("/", O_RDONLY | O_DIRECTORY, Caller::root())
            .expect("root");
        let names: Vec<String> = fs
            .entries(root)
            .expect("entries")
            .into_iter()
            .map(|e| e.name)
            .collect();
        assert!(names.contains(&String::from("self")));
        assert!(names.contains(&String::from("meminfo")));
        assert!(names.contains(&String::from("cpuinfo")));
        assert!(names.contains(&String::from("42")));
        assert!(names.contains(&String::from("1")));
    }

    #[test]
    fn self_symlink_and_traversal_match_caller_pid() {
        let mut fs = ProcFs::new(MockProcDataSource::default());
        let caller = Caller::new(42, 1000, 1000);
        let link = fs
            .open("self", O_SYMLINK | O_RDONLY, caller)
            .expect("self link");
        assert_eq!(read_all(&mut fs, link), "42");
        assert_eq!(
            fs.stat(link).expect("stat").st_mode & syscall::flag::MODE_TYPE,
            syscall::flag::MODE_SYMLINK
        );

        let status = fs
            .open("self/status", O_RDONLY, caller)
            .expect("self/status");
        let body = read_all(&mut fs, status);
        assert!(body.contains("Name:\tapp\n"));
        assert!(body.contains("Tgid:\t42\n"));
        assert!(body.contains("Threads:\t2\n"));
    }

    #[test]
    fn maps_exe_and_fd_enforce_owner_permissions() {
        let mut fs = ProcFs::new(MockProcDataSource::default());
        let other = Caller::new(99, 2000, 2000);
        assert_eq!(
            fs.open("42/maps", O_RDONLY, other).expect_err("denied"),
            FsError::PermissionDenied
        );
        assert_eq!(
            fs.open("42/fd", O_RDONLY | O_DIRECTORY, other)
                .expect_err("denied"),
            FsError::PermissionDenied
        );
        assert_eq!(
            fs.open("42/exe", O_SYMLINK | O_RDONLY, other)
                .expect_err("denied"),
            FsError::PermissionDenied
        );

        // Owner can read maps, exe symlink, and fd symlink.
        let owner = Caller::new(42, 1000, 1000);
        let maps = fs.open("42/maps", O_RDONLY, owner).expect("maps");
        let maps_text = read_all(&mut fs, maps);
        assert!(maps_text.contains("000000400000-000000404000 r-xp"));
        assert!(maps_text.contains("/usr/bin/app"));

        let exe = fs.open("42/exe", O_SYMLINK | O_RDONLY, owner).expect("exe");
        assert_eq!(read_all(&mut fs, exe), "/usr/bin/app");
        // Following /proc/42/exe without O_SYMLINK redirects across schemes.
        assert_eq!(
            fs.open("42/exe", O_RDONLY, owner).expect_err("exdev"),
            FsError::CrossSchemeSymlink
        );

        let fd3 = fs
            .open("42/fd/3", O_SYMLINK | O_RDONLY, owner)
            .expect("fd3");
        assert_eq!(read_all(&mut fs, fd3), "pipe:[7]");
    }

    #[test]
    fn meminfo_cpuinfo_uptime_stat_version_mounts_format_cleanly() {
        let mut fs = ProcFs::new(MockProcDataSource::default());
        let root = Caller::root();

        let mem = fs.open("meminfo", O_RDONLY, root).expect("meminfo");
        assert!(read_all(&mut fs, mem).contains("MemTotal:         524288 kB"));

        let cpu = fs.open("cpuinfo", O_RDONLY, root).expect("cpuinfo");
        let cpu_txt = read_all(&mut fs, cpu);
        assert!(cpu_txt.contains("processor\t: 0"));
        assert!(cpu_txt.contains("processor\t: 1"));
        assert!(cpu_txt.contains("AuthenticAMD"));

        let up = fs.open("uptime", O_RDONLY, root).expect("uptime");
        assert_eq!(read_all(&mut fs, up), "123.45 123.45\n");

        let stat = fs.open("stat", O_RDONLY, root).expect("stat");
        let st_txt = read_all(&mut fs, stat);
        assert!(st_txt.contains("ctxt 4321\n"));
        assert!(st_txt.contains("btime 1700000000\n"));

        let ver = fs.open("version", O_RDONLY, root).expect("version");
        assert!(read_all(&mut fs, ver).starts_with("Linux version 6.12.0-ferric"));

        let mounts = fs.open("mounts", O_RDONLY, root).expect("mounts");
        let m_txt = read_all(&mut fs, mounts);
        assert!(m_txt.contains("proc /proc proc"));
        assert!(m_txt.contains("/scheme/ext4-linux /scheme/ext4-linux ext4"));

        // Read-only enforcement.
        assert_eq!(
            fs.open("meminfo", O_WRONLY, root).expect_err("ro"),
            FsError::ReadOnly
        );
    }

    #[test]
    fn short_comm_handles_multibyte_utf8_spanning_byte_15() {
        // 14 ASCII bytes + 4-byte emoji spans byte index 15.
        let name = "/usr/bin/0123456789abcd🦀tail";
        assert_eq!(short_comm(name), "0123456789abcd");
    }

    #[test]
    fn thread_self_resolves_to_caller_tid_task_directory() {
        let mut src = MockProcDataSource::default();
        src.sys_proc.get_or_insert_default().push_str(
            "context 1048576 pid 42 euid 1000 egid 1000 status runnable cpu 1 running yes active_ns 100 sched_ns 100 name /usr/bin/app\n\
             memory private 4096 shared 0 kernel 4096\n",
        );
        let mut fs = ProcFs::new(src);
        let worker = Caller::with_tid(42, 1_048_576, 1000, 1000);

        let link = fs
            .open("thread-self", O_SYMLINK | O_RDONLY, worker)
            .expect("thread-self link");
        assert_eq!(read_all(&mut fs, link), "42/task/1048576");

        let dir = fs
            .open("thread-self", O_RDONLY | O_DIRECTORY, worker)
            .expect("thread-self dir");
        assert_eq!(fs.path(dir).expect("path"), "/42/task/1048576");

        let status = fs
            .open("thread-self/status", O_RDONLY, worker)
            .expect("thread-self/status");
        let txt = read_all(&mut fs, status);
        assert!(txt.contains("Tgid:\t42\n"));
        assert!(txt.contains("Pid:\t1048576\n"));
    }
}
