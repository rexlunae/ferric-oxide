//! Clean-room `/sys` (`sysfs`) virtual filesystem derived from `sysfs(5)`.
//!
//! Exposes CPU topology (`/sys/devices/system/cpu/{online,possible,present,cpuN}`),
//! PCI device enumeration (`/sys/bus/pci/devices/*`), device classes
//! (`/sys/class/{drm,input,block,net,tty,misc}`), `/sys/dev/{char,block}`,
//! `/sys/fs`, and `/sys/kernel`.

use std::fmt::Write as _;

use syscall::data::Stat;

use crate::vfs::{
    Caller, DirRecord, FsError, HandleId, HandleTable, NodeKind, VirtualFs,
    check_readonly_open_flags, make_stat, normalize_scheme_path, read_slice_at, synthetic_inode,
};

const SYSFS_SALT: u64 = 0x5359_5346_5300_0002;

/// Hardware and scheme inventory supplied to [`SysFs`].
pub trait SysDataSource {
    /// Number of online CPUs (at least 1).
    fn cpu_count(&mut self) -> usize;

    /// PCI bus addresses (formatted as `DDDD:BB:DD.F`, e.g. `0000:00:01.0`).
    fn pci_devices(&mut self) -> Vec<String>;

    /// Active Redox scheme names from `/scheme` used to populate `/sys/class/*`.
    fn active_schemes(&mut self) -> Vec<String>;
}

/// Deterministic in-memory [`SysDataSource`] for host unit tests.
#[derive(Clone, Debug)]
pub struct MockSysDataSource {
    /// Synthetic online CPU count.
    pub cpus: usize,
    /// Synthetic PCI device addresses.
    pub pci: Vec<String>,
    /// Synthetic active scheme list.
    pub schemes: Vec<String>,
}

impl Default for MockSysDataSource {
    fn default() -> Self {
        Self {
            cpus: 4,
            pci: vec![String::from("0000:00:01.0"), String::from("0000:00:02.0")],
            schemes: vec![
                String::from("display.virtio-gpu"),
                String::from("input"),
                String::from("disk.nvme0"),
                String::from("network.virtio0"),
                String::from("pty"),
            ],
        }
    }
}

impl SysDataSource for MockSysDataSource {
    fn cpu_count(&mut self) -> usize {
        self.cpus.max(1)
    }

    fn pci_devices(&mut self) -> Vec<String> {
        self.pci.clone()
    }

    fn active_schemes(&mut self) -> Vec<String> {
        self.schemes.clone()
    }
}

#[derive(Clone, Debug)]
struct SysHandle {
    path: String,
    kind: NodeKind,
    data: Vec<u8>,
    entries: Vec<DirRecord>,
}

/// Virtual `/sys` filesystem served by `sysfsd`.
pub struct SysFs<D: SysDataSource> {
    source: D,
    handles: HandleTable<SysHandle>,
}

impl<D: SysDataSource> SysFs<D> {
    /// Creates a new [`SysFs`] backed by `source`.
    #[must_use]
    pub fn new(source: D) -> Self {
        Self {
            source,
            handles: HandleTable::new(),
        }
    }

    fn insert_dir(&mut self, path: String, entries: Vec<DirRecord>) -> HandleId {
        self.handles.insert(SysHandle {
            path,
            kind: NodeKind::Directory,
            data: Vec::new(),
            entries,
        })
    }

    fn insert_file(&mut self, path: String, data: Vec<u8>) -> HandleId {
        self.handles.insert(SysHandle {
            path,
            kind: NodeKind::Regular,
            data,
            entries: Vec::new(),
        })
    }

    fn open_class(
        &mut self,
        class_name: &str,
        rest: &[&str],
        flags: usize,
        raw_path: &str,
    ) -> Result<HandleId, FsError> {
        let schemes = self.source.active_schemes();
        let devices = class_entries(class_name, &schemes);
        match rest {
            [] => {
                check_readonly_open_flags(NodeKind::Directory, flags, raw_path)?;
                let base = format!("/class/{class_name}");
                let entries = devices
                    .iter()
                    .map(|(name, _)| dir_rec(&format!("{base}/{name}"), name, NodeKind::Directory))
                    .collect();
                Ok(self.insert_dir(base, entries))
            }
            [dev_name] => {
                let (_, _) = devices
                    .iter()
                    .find(|(name, _)| name == dev_name)
                    .ok_or(FsError::NotFound)?;
                check_readonly_open_flags(NodeKind::Directory, flags, raw_path)?;
                let base = format!("/class/{class_name}/{dev_name}");
                let mut entries = vec![dir_rec(
                    &format!("{base}/uevent"),
                    "uevent",
                    NodeKind::Regular,
                )];
                if class_dev_numbers(class_name, dev_name).is_some() {
                    entries.push(dir_rec(&format!("{base}/dev"), "dev", NodeKind::Regular));
                }
                Ok(self.insert_dir(base, entries))
            }
            [dev_name, "dev"] => {
                let (_, _) = devices
                    .iter()
                    .find(|(name, _)| name == dev_name)
                    .ok_or(FsError::NotFound)?;
                let (major, minor) =
                    class_dev_numbers(class_name, dev_name).ok_or(FsError::NotFound)?;
                check_readonly_open_flags(NodeKind::Regular, flags, raw_path)?;
                let body = format!("{major}:{minor}\n");
                Ok(self.insert_file(
                    format!("/class/{class_name}/{dev_name}/dev"),
                    body.into_bytes(),
                ))
            }
            [dev_name, "uevent"] => {
                let (_, scheme) = devices
                    .iter()
                    .find(|(name, _)| name == dev_name)
                    .ok_or(FsError::NotFound)?;
                check_readonly_open_flags(NodeKind::Regular, flags, raw_path)?;
                let body = if let Some((major, minor)) = class_dev_numbers(class_name, dev_name) {
                    let devnode = match class_name {
                        "drm" => format!("dri/{dev_name}"),
                        "input" => format!("input/{dev_name}"),
                        _ => (*dev_name).to_owned(),
                    };
                    format!(
                        "MAJOR={major}\nMINOR={minor}\nDEVNAME={devnode}\nSUBSYSTEM={class_name}\nFERRIC_SCHEME={scheme}\n"
                    )
                } else {
                    format!("DEVNAME={dev_name}\nSUBSYSTEM={class_name}\nFERRIC_SCHEME={scheme}\n")
                };
                Ok(self.insert_file(
                    format!("/class/{class_name}/{dev_name}/uevent"),
                    body.into_bytes(),
                ))
            }
            _ => Err(FsError::NotFound),
        }
    }

    fn open_cpu_tree(
        &mut self,
        rest: &[&str],
        flags: usize,
        raw_path: &str,
    ) -> Result<HandleId, FsError> {
        let cpus = self.source.cpu_count().max(1);
        let range = if cpus == 1 {
            String::from("0\n")
        } else {
            format!("0-{}\n", cpus - 1)
        };
        match rest {
            [] => {
                check_readonly_open_flags(NodeKind::Directory, flags, raw_path)?;
                let mut entries = vec![
                    dir_rec("/devices/system/cpu/online", "online", NodeKind::Regular),
                    dir_rec(
                        "/devices/system/cpu/possible",
                        "possible",
                        NodeKind::Regular,
                    ),
                    dir_rec("/devices/system/cpu/present", "present", NodeKind::Regular),
                ];
                for i in 0..cpus {
                    let name = format!("cpu{i}");
                    entries.push(dir_rec(
                        &format!("/devices/system/cpu/{name}"),
                        &name,
                        NodeKind::Directory,
                    ));
                }
                Ok(self.insert_dir(String::from("/devices/system/cpu"), entries))
            }
            ["online"] | ["possible"] | ["present"] => {
                check_readonly_open_flags(NodeKind::Regular, flags, raw_path)?;
                let leaf = rest[0];
                Ok(self.insert_file(format!("/devices/system/cpu/{leaf}"), range.into_bytes()))
            }
            [cpu_dir, leaf @ ..] => {
                let idx_str = cpu_dir.strip_prefix("cpu").ok_or(FsError::NotFound)?;
                let idx = idx_str.parse::<usize>().map_err(|_| FsError::NotFound)?;
                if idx >= cpus {
                    return Err(FsError::NotFound);
                }
                match leaf {
                    [] => {
                        check_readonly_open_flags(NodeKind::Directory, flags, raw_path)?;
                        let base = format!("/devices/system/cpu/cpu{idx}");
                        let entries = vec![
                            dir_rec(&format!("{base}/online"), "online", NodeKind::Regular),
                            dir_rec(&format!("{base}/topology"), "topology", NodeKind::Directory),
                        ];
                        Ok(self.insert_dir(base, entries))
                    }
                    ["online"] => {
                        check_readonly_open_flags(NodeKind::Regular, flags, raw_path)?;
                        Ok(self.insert_file(
                            format!("/devices/system/cpu/cpu{idx}/online"),
                            b"1\n".to_vec(),
                        ))
                    }
                    ["topology"] => {
                        check_readonly_open_flags(NodeKind::Directory, flags, raw_path)?;
                        let base = format!("/devices/system/cpu/cpu{idx}/topology");
                        let entries = vec![
                            dir_rec(&format!("{base}/core_id"), "core_id", NodeKind::Regular),
                            dir_rec(
                                &format!("{base}/physical_package_id"),
                                "physical_package_id",
                                NodeKind::Regular,
                            ),
                        ];
                        Ok(self.insert_dir(base, entries))
                    }
                    ["topology", "core_id"] => {
                        check_readonly_open_flags(NodeKind::Regular, flags, raw_path)?;
                        Ok(self.insert_file(
                            format!("/devices/system/cpu/cpu{idx}/topology/core_id"),
                            format!("{idx}\n").into_bytes(),
                        ))
                    }
                    ["topology", "physical_package_id"] => {
                        check_readonly_open_flags(NodeKind::Regular, flags, raw_path)?;
                        Ok(self.insert_file(
                            format!("/devices/system/cpu/cpu{idx}/topology/physical_package_id"),
                            b"0\n".to_vec(),
                        ))
                    }
                    _ => Err(FsError::NotFound),
                }
            }
        }
    }

    fn open_pci_devices(
        &mut self,
        rest: &[&str],
        flags: usize,
        raw_path: &str,
    ) -> Result<HandleId, FsError> {
        let devs = self.source.pci_devices();
        match rest {
            [] => {
                check_readonly_open_flags(NodeKind::Directory, flags, raw_path)?;
                let entries = devs
                    .iter()
                    .map(|addr| {
                        dir_rec(
                            &format!("/bus/pci/devices/{addr}"),
                            addr,
                            NodeKind::Directory,
                        )
                    })
                    .collect();
                Ok(self.insert_dir(String::from("/bus/pci/devices"), entries))
            }
            [addr, attr @ ..] => {
                if !devs.iter().any(|d| d == addr) {
                    return Err(FsError::NotFound);
                }
                match attr {
                    [] => {
                        check_readonly_open_flags(NodeKind::Directory, flags, raw_path)?;
                        let base = format!("/bus/pci/devices/{addr}");
                        let entries = vec![
                            dir_rec(&format!("{base}/uevent"), "uevent", NodeKind::Regular),
                            dir_rec(&format!("{base}/modalias"), "modalias", NodeKind::Regular),
                        ];
                        Ok(self.insert_dir(base, entries))
                    }
                    ["uevent"] => {
                        check_readonly_open_flags(NodeKind::Regular, flags, raw_path)?;
                        let mut body = String::new();
                        let _ = writeln!(body, "PCI_SLOT_NAME={addr}");
                        let _ = writeln!(body, "SUBSYSTEM=pci");
                        Ok(self.insert_file(
                            format!("/bus/pci/devices/{addr}/uevent"),
                            body.into_bytes(),
                        ))
                    }
                    ["modalias"] => {
                        check_readonly_open_flags(NodeKind::Regular, flags, raw_path)?;
                        Ok(self.insert_file(
                            format!("/bus/pci/devices/{addr}/modalias"),
                            format!("pci:slot={addr}\n").into_bytes(),
                        ))
                    }
                    _ => Err(FsError::NotFound),
                }
            }
        }
    }
}

impl<D: SysDataSource> VirtualFs for SysFs<D> {
    fn scheme_name(&self) -> &str {
        "sysfs"
    }

    fn open_root(&mut self) -> Result<HandleId, FsError> {
        self.open("/", 0, Caller::root())
    }

    fn open(&mut self, path: &str, flags: usize, _caller: Caller) -> Result<HandleId, FsError> {
        let norm = normalize_scheme_path(path)?;
        if norm == "/" {
            check_readonly_open_flags(NodeKind::Directory, flags, path)?;
            let entries = vec![
                dir_rec("/bus", "bus", NodeKind::Directory),
                dir_rec("/class", "class", NodeKind::Directory),
                dir_rec("/dev", "dev", NodeKind::Directory),
                dir_rec("/devices", "devices", NodeKind::Directory),
                dir_rec("/fs", "fs", NodeKind::Directory),
                dir_rec("/kernel", "kernel", NodeKind::Directory),
            ];
            return Ok(self.insert_dir(String::from("/"), entries));
        }

        let segs: Vec<&str> = norm.trim_start_matches('/').split('/').collect();
        match segs.as_slice() {
            ["bus"] => {
                check_readonly_open_flags(NodeKind::Directory, flags, path)?;
                Ok(self.insert_dir(
                    String::from("/bus"),
                    vec![dir_rec("/bus/pci", "pci", NodeKind::Directory)],
                ))
            }
            ["bus", "pci"] => {
                check_readonly_open_flags(NodeKind::Directory, flags, path)?;
                Ok(self.insert_dir(
                    String::from("/bus/pci"),
                    vec![dir_rec("/bus/pci/devices", "devices", NodeKind::Directory)],
                ))
            }
            ["bus", "pci", "devices", rest @ ..] => self.open_pci_devices(rest, flags, path),
            ["class"] => {
                check_readonly_open_flags(NodeKind::Directory, flags, path)?;
                let entries = ["block", "drm", "input", "misc", "net", "tty"]
                    .iter()
                    .map(|c| dir_rec(&format!("/class/{c}"), c, NodeKind::Directory))
                    .collect();
                Ok(self.insert_dir(String::from("/class"), entries))
            }
            ["class", class_name, rest @ ..]
                if matches!(
                    *class_name,
                    "block" | "drm" | "input" | "misc" | "net" | "tty"
                ) =>
            {
                self.open_class(class_name, rest, flags, path)
            }
            ["dev"] => {
                check_readonly_open_flags(NodeKind::Directory, flags, path)?;
                Ok(self.insert_dir(
                    String::from("/dev"),
                    vec![
                        dir_rec("/dev/block", "block", NodeKind::Directory),
                        dir_rec("/dev/char", "char", NodeKind::Directory),
                    ],
                ))
            }
            ["dev", kind @ ("block" | "char")] => {
                check_readonly_open_flags(NodeKind::Directory, flags, path)?;
                Ok(self.insert_dir(format!("/dev/{kind}"), Vec::new()))
            }
            ["devices"] => {
                check_readonly_open_flags(NodeKind::Directory, flags, path)?;
                Ok(self.insert_dir(
                    String::from("/devices"),
                    vec![
                        dir_rec("/devices/system", "system", NodeKind::Directory),
                        dir_rec("/devices/virtual", "virtual", NodeKind::Directory),
                    ],
                ))
            }
            ["devices", "virtual"] => {
                check_readonly_open_flags(NodeKind::Directory, flags, path)?;
                Ok(self.insert_dir(String::from("/devices/virtual"), Vec::new()))
            }
            ["devices", "system"] => {
                check_readonly_open_flags(NodeKind::Directory, flags, path)?;
                Ok(self.insert_dir(
                    String::from("/devices/system"),
                    vec![dir_rec("/devices/system/cpu", "cpu", NodeKind::Directory)],
                ))
            }
            ["devices", "system", "cpu", rest @ ..] => self.open_cpu_tree(rest, flags, path),
            ["fs"] => {
                check_readonly_open_flags(NodeKind::Directory, flags, path)?;
                Ok(self.insert_dir(
                    String::from("/fs"),
                    vec![
                        dir_rec("/fs/cgroup", "cgroup", NodeKind::Directory),
                        dir_rec("/fs/ext4", "ext4", NodeKind::Directory),
                    ],
                ))
            }
            ["fs", sub @ ("cgroup" | "ext4")] => {
                check_readonly_open_flags(NodeKind::Directory, flags, path)?;
                Ok(self.insert_dir(format!("/fs/{sub}"), Vec::new()))
            }
            ["kernel"] => {
                check_readonly_open_flags(NodeKind::Directory, flags, path)?;
                Ok(self.insert_dir(
                    String::from("/kernel"),
                    vec![dir_rec(
                        "/kernel/uevent_seqnum",
                        "uevent_seqnum",
                        NodeKind::Regular,
                    )],
                ))
            }
            ["kernel", "uevent_seqnum"] => {
                check_readonly_open_flags(NodeKind::Regular, flags, path)?;
                Ok(self.insert_file(String::from("/kernel/uevent_seqnum"), b"1\n".to_vec()))
            }
            _ => Err(FsError::NotFound),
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
        let ino = synthetic_inode(SYSFS_SALT, &h.path);
        let perm = if h.kind == NodeKind::Directory {
            0o555
        } else {
            0o444
        };
        let size = if h.kind == NodeKind::Directory {
            0
        } else {
            h.data.len() as u64
        };
        Ok(make_stat(ino, h.kind, perm, 0, 0, size))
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
        ino: synthetic_inode(SYSFS_SALT, full_path),
        name: name.to_owned(),
        kind,
    }
}

/// Normalizes a Redox `pcid` scheme name (e.g. `0000--00--01.0`) to standard
/// Linux PCI BDF notation (`0000:00:01.0`).
#[must_use]
pub fn normalize_pci_bdf(raw: &str) -> String {
    raw.replace("--", ":")
}

/// Maps active Redox scheme names into `(linux_name, redox_scheme)` entries for
/// a given `/sys/class/<class>` directory.
#[must_use]
pub fn class_entries(class_name: &str, schemes: &[String]) -> Vec<(String, String)> {
    if class_name == "drm" {
        return crate::enumerate_drm_cards(schemes)
            .into_iter()
            .enumerate()
            .map(|(idx, scheme)| (format!("card{idx}"), scheme))
            .collect();
    }
    let mut out = Vec::new();
    let mut idx = 0usize;
    for s in schemes {
        match class_name {
            "block"
                if s.starts_with("disk")
                    || s.starts_with("nvme")
                    || s.starts_with("virtio-blk")
                    || s.starts_with("ahci") =>
            {
                out.push((s.replace('.', "_"), s.clone()));
            }
            "net" if s.starts_with("network") => {
                out.push((format!("eth{idx}"), s.clone()));
                idx += 1;
            }
            "tty" if s == "pty" || s.starts_with("fbcon") => {
                out.push((s.replace('.', "_"), s.clone()));
            }
            _ => {}
        }
    }
    if class_name == "input" {
        // Expose the two virtual evdev nodes served by `devfsd`
        // (`/dev/input/event0` keyboard, `/dev/input/event1` pointer).
        let input_scheme = schemes
            .iter()
            .find(|s| *s == "input" || s.starts_with("input."))
            .cloned()
            .unwrap_or_else(|| String::from("dev"));
        out.push((String::from("event0"), input_scheme.clone()));
        out.push((String::from("event1"), input_scheme));
    }
    out
}

fn class_dev_numbers(class_name: &str, dev_name: &str) -> Option<(u64, u64)> {
    match class_name {
        "drm" => {
            let minor = dev_name.strip_prefix("card")?.parse::<u64>().ok()?;
            Some((ferric_linux_abi::drm_evdev::drm::MAJOR, minor))
        }
        "input" => {
            let idx = dev_name.strip_prefix("event")?.parse::<u64>().ok()?;
            Some((
                ferric_linux_abi::drm_evdev::evdev::INPUT_MAJOR,
                ferric_linux_abi::drm_evdev::evdev::EVDEV_MINOR_BASE.saturating_add(idx),
            ))
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use syscall::flag::{O_DIRECTORY, O_RDONLY, O_WRONLY};

    fn read_str<D: SysDataSource>(fs: &mut SysFs<D>, id: HandleId) -> String {
        let mut buf = [0u8; 256];
        let n = fs.read(id, 0, &mut buf).expect("read");
        String::from_utf8(buf[..n].to_vec()).expect("utf8")
    }

    #[test]
    fn cpu_topology_and_pci_devices_are_exposed() {
        let mut fs = SysFs::new(MockSysDataSource::default());
        let root = Caller::root();

        let online = fs
            .open("devices/system/cpu/online", O_RDONLY, root)
            .expect("online");
        assert_eq!(read_str(&mut fs, online), "0-3\n");

        let core2 = fs
            .open("devices/system/cpu/cpu2/topology/core_id", O_RDONLY, root)
            .expect("core_id");
        assert_eq!(read_str(&mut fs, core2), "2\n");

        let pci_dir = fs
            .open("bus/pci/devices", O_RDONLY | O_DIRECTORY, root)
            .expect("pci dir");
        let pci_names: Vec<String> = fs
            .entries(pci_dir)
            .expect("entries")
            .into_iter()
            .map(|e| e.name)
            .collect();
        assert_eq!(pci_names, vec!["0000:00:01.0", "0000:00:02.0"]);

        let uevent = fs
            .open("bus/pci/devices/0000:00:01.0/uevent", O_RDONLY, root)
            .expect("uevent");
        assert!(read_str(&mut fs, uevent).contains("PCI_SLOT_NAME=0000:00:01.0"));
    }

    #[test]
    fn classes_reflect_active_schemes_and_reject_writes() {
        let mut fs = SysFs::new(MockSysDataSource::default());
        let root = Caller::root();

        let drm = fs
            .open("class/drm/card0/uevent", O_RDONLY, root)
            .expect("drm card0");
        let drm_uevent = read_str(&mut fs, drm);
        assert!(drm_uevent.contains("FERRIC_SCHEME=display.virtio-gpu"));
        assert!(drm_uevent.contains("MAJOR=226\nMINOR=0\nDEVNAME=dri/card0\n"));

        let drm_dev = fs
            .open("class/drm/card0/dev", O_RDONLY, root)
            .expect("drm card0 dev");
        assert_eq!(read_str(&mut fs, drm_dev), "226:0\n");

        let input = fs
            .open("class/input/event0/uevent", O_RDONLY, root)
            .expect("input event0");
        let input_uevent = read_str(&mut fs, input);
        assert!(input_uevent.contains("SUBSYSTEM=input"));
        assert!(input_uevent.contains("MAJOR=13\nMINOR=64\nDEVNAME=input/event0\n"));

        let ev0_dev = fs
            .open("class/input/event0/dev", O_RDONLY, root)
            .expect("ev0 dev");
        assert_eq!(read_str(&mut fs, ev0_dev), "13:64\n");
        let ev1_dev = fs
            .open("class/input/event1/dev", O_RDONLY, root)
            .expect("ev1 dev");
        assert_eq!(read_str(&mut fs, ev1_dev), "13:65\n");

        assert_eq!(
            fs.open("kernel/uevent_seqnum", O_WRONLY, root)
                .expect_err("ro"),
            FsError::ReadOnly
        );
    }
}
