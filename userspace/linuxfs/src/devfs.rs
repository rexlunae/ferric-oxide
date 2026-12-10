//! Clean-room `/dev` (`devfs`) virtual filesystem derived from `null(4)`,
//! `zero(4)`, `full(4)`, `random(4)`, `ptmx(4)`, and `tmpfs(5)`.
//!
//! Serves `/dev/{null,zero,full,random,urandom,tty,ptmx,pts/*,shm/*,fd,stdin,
//! stdout,stderr,dri,input}`. `/dev/shm` is an in-memory read-write temporary
//! store with POSIX permission and sticky-bit unlink enforcement.

use std::collections::BTreeMap;

use syscall::data::{Stat, StatVfs};
use syscall::flag::{
    O_ACCMODE, O_CREAT, O_DIRECTORY, O_EXCL, O_NOFOLLOW, O_RDONLY, O_STAT, O_SYMLINK, O_TRUNC,
    O_WRONLY,
};

use crate::vfs::{
    Caller, DirRecord, FsError, HandleId, HandleTable, NodeKind, VirtualFs,
    check_readonly_open_flags, join_relative_path, make_stat, normalize_scheme_path, read_slice_at,
    synthetic_inode,
};

const DEVFS_SALT: u64 = 0x4445_5646_5300_0003;
const SHM_MAX_FILE_BYTES: usize = 64 * 1024 * 1024;

/// Host/Redox backend supplying randomness and PTY enumeration to [`DevFs`].
pub trait DevBackend {
    /// Fills `buf` with cryptographically strong random bytes (`/dev/random`,
    /// `/dev/urandom`).
    ///
    /// # Errors
    ///
    /// Returns [`FsError`] if the underlying entropy source fails.
    fn fill_random(&mut self, buf: &mut [u8]) -> Result<usize, FsError>;

    /// Lists active slave PTY entry names under `/dev/pts`.
    fn list_pts(&mut self) -> Vec<String>;
}

/// Deterministic [`DevBackend`] for host unit tests and examples.
#[derive(Clone, Debug)]
pub struct MockDevBackend {
    counter: u8,
    /// Synthetic PTY slave names listed in `/dev/pts`.
    pub pts_entries: Vec<String>,
}

impl Default for MockDevBackend {
    fn default() -> Self {
        Self {
            counter: 0x42,
            pts_entries: vec![String::from("0"), String::from("1")],
        }
    }
}

impl DevBackend for MockDevBackend {
    fn fill_random(&mut self, buf: &mut [u8]) -> Result<usize, FsError> {
        for slot in buf.iter_mut() {
            *slot = self.counter;
            self.counter = self.counter.wrapping_add(17);
        }
        Ok(buf.len())
    }

    fn list_pts(&mut self) -> Vec<String> {
        self.pts_entries.clone()
    }
}

#[derive(Clone, Debug)]
struct ShmFile {
    uid: u32,
    gid: u32,
    perm: u16,
    data: Vec<u8>,
}

#[derive(Clone, Debug)]
enum DevHandleKind {
    Directory(Vec<DirRecord>),
    Symlink(String),
    Null,
    Zero,
    Full,
    Random,
    ShmFile {
        name: String,
        readable: bool,
        writable: bool,
    },
}

#[derive(Clone, Debug)]
struct DevHandle {
    path: String,
    kind: DevHandleKind,
    uid: u32,
    gid: u32,
    perm: u16,
}

/// Virtual `/dev` filesystem served by `devfsd`.
pub struct DevFs<B: DevBackend> {
    backend: B,
    handles: HandleTable<DevHandle>,
    shm: BTreeMap<String, ShmFile>,
}

impl<B: DevBackend> DevFs<B> {
    /// Creates a new [`DevFs`] backed by `backend`.
    #[must_use]
    pub fn new(backend: B) -> Self {
        Self {
            backend,
            handles: HandleTable::new(),
            shm: BTreeMap::new(),
        }
    }

    fn insert_handle(
        &mut self,
        path: String,
        kind: DevHandleKind,
        uid: u32,
        gid: u32,
        perm: u16,
    ) -> HandleId {
        self.handles.insert(DevHandle {
            path,
            kind,
            uid,
            gid,
            perm,
        })
    }

    fn open_char_device(
        &mut self,
        path: &str,
        raw_path: &str,
        flags: usize,
        dev: DevHandleKind,
    ) -> Result<HandleId, FsError> {
        let is_stat = (flags & O_STAT) != 0;
        let wants_dir = (flags & O_DIRECTORY) != 0 || raw_path.ends_with('/');
        if wants_dir {
            return Err(FsError::NotDirectory);
        }
        if !is_stat && (flags & (O_CREAT | O_EXCL)) == (O_CREAT | O_EXCL) {
            return Err(FsError::AlreadyExists);
        }
        Ok(self.insert_handle(path.to_owned(), dev, 0, 0, 0o666))
    }

    fn open_symlink(
        &mut self,
        path: &str,
        target: String,
        flags: usize,
        raw_path: &str,
    ) -> Result<HandleId, FsError> {
        check_readonly_open_flags(NodeKind::Symlink, flags, raw_path)?;
        Ok(self.insert_handle(path.to_owned(), DevHandleKind::Symlink(target), 0, 0, 0o777))
    }

    fn open_shm_file(
        &mut self,
        name: &str,
        flags: usize,
        raw_path: &str,
        caller: Caller,
    ) -> Result<HandleId, FsError> {
        if name.is_empty() || name.contains('/') {
            return Err(FsError::NotFound);
        }
        let is_stat = (flags & O_STAT) != 0;
        let wants_dir = (flags & O_DIRECTORY) != 0 || raw_path.ends_with('/');
        if wants_dir {
            return Err(FsError::NotDirectory);
        }
        let accmode = flags & O_ACCMODE;
        let readable =
            !is_stat && (accmode == O_RDONLY || accmode == (O_RDONLY | O_WRONLY) || accmode == 0);
        let writable = !is_stat && (accmode == O_WRONLY || accmode == (O_RDONLY | O_WRONLY));
        let create = (flags & O_CREAT) != 0;
        let excl = (flags & O_EXCL) != 0;
        let trunc = (flags & O_TRUNC) != 0;

        if let Some(existing) = self.shm.get_mut(name) {
            if create && excl {
                return Err(FsError::AlreadyExists);
            }
            if !is_stat {
                check_perm(
                    existing.uid,
                    existing.gid,
                    existing.perm,
                    caller,
                    readable,
                    writable,
                )?;
                if trunc && writable {
                    existing.data.clear();
                }
            }
            let (uid, gid, perm) = (existing.uid, existing.gid, existing.perm);
            return Ok(self.insert_handle(
                format!("/shm/{name}"),
                DevHandleKind::ShmFile {
                    name: name.to_owned(),
                    readable,
                    writable,
                },
                uid,
                gid,
                perm,
            ));
        }

        if !create {
            return Err(FsError::NotFound);
        }
        let mode = ((flags & 0o777) as u16).max(0o600);
        self.shm.insert(
            name.to_owned(),
            ShmFile {
                uid: caller.uid,
                gid: caller.gid,
                perm: mode,
                data: Vec::new(),
            },
        );
        Ok(self.insert_handle(
            format!("/shm/{name}"),
            DevHandleKind::ShmFile {
                name: name.to_owned(),
                readable,
                writable,
            },
            caller.uid,
            caller.gid,
            mode,
        ))
    }
}

impl<B: DevBackend> VirtualFs for DevFs<B> {
    fn scheme_name(&self) -> &str {
        "dev"
    }

    fn open_root(&mut self) -> Result<HandleId, FsError> {
        self.open("/", 0, Caller::root())
    }

    fn open(&mut self, path: &str, flags: usize, caller: Caller) -> Result<HandleId, FsError> {
        let norm = normalize_scheme_path(path)?;
        if norm == "/" {
            check_readonly_open_flags(NodeKind::Directory, flags, path)?;
            let entries = vec![
                dir_rec("/dri", "dri", NodeKind::Directory),
                dir_rec("/fd", "fd", NodeKind::Symlink),
                dir_rec("/full", "full", NodeKind::CharDevice),
                dir_rec("/input", "input", NodeKind::Directory),
                dir_rec("/null", "null", NodeKind::CharDevice),
                dir_rec("/ptmx", "ptmx", NodeKind::Symlink),
                dir_rec("/pts", "pts", NodeKind::Directory),
                dir_rec("/random", "random", NodeKind::CharDevice),
                dir_rec("/shm", "shm", NodeKind::Directory),
                dir_rec("/stderr", "stderr", NodeKind::Symlink),
                dir_rec("/stdin", "stdin", NodeKind::Symlink),
                dir_rec("/stdout", "stdout", NodeKind::Symlink),
                dir_rec("/tty", "tty", NodeKind::Symlink),
                dir_rec("/urandom", "urandom", NodeKind::CharDevice),
                dir_rec("/zero", "zero", NodeKind::CharDevice),
            ];
            return Ok(self.insert_handle(
                String::from("/"),
                DevHandleKind::Directory(entries),
                0,
                0,
                0o755,
            ));
        }

        let segs: Vec<&str> = norm.trim_start_matches('/').split('/').collect();
        match segs.as_slice() {
            ["null"] => self.open_char_device("/null", path, flags, DevHandleKind::Null),
            ["zero"] => self.open_char_device("/zero", path, flags, DevHandleKind::Zero),
            ["full"] => self.open_char_device("/full", path, flags, DevHandleKind::Full),
            ["random"] => self.open_char_device("/random", path, flags, DevHandleKind::Random),
            ["urandom"] => self.open_char_device("/urandom", path, flags, DevHandleKind::Random),
            ["tty"] => self.open_symlink("/tty", String::from("/scheme/libc/tty"), flags, path),
            ["ptmx"] => self.open_symlink("/ptmx", String::from("/scheme/pty/ptmx"), flags, path),
            ["fd"] => self.open_symlink("/fd", String::from("/proc/self/fd"), flags, path),
            ["fd", rest @ ..] => {
                // Redirect `/dev/fd/<n>` across schemes to `/proc/self/fd/<n>`.
                let target = format!("/proc/self/fd/{}", rest.join("/"));
                self.open_symlink(&norm, target, flags, path)
            }
            ["stdin"] => self.open_symlink("/stdin", String::from("/proc/self/fd/0"), flags, path),
            ["stdout"] => {
                self.open_symlink("/stdout", String::from("/proc/self/fd/1"), flags, path)
            }
            ["stderr"] => {
                self.open_symlink("/stderr", String::from("/proc/self/fd/2"), flags, path)
            }
            ["pts"] => {
                check_readonly_open_flags(NodeKind::Directory, flags, path)?;
                let entries = self
                    .backend
                    .list_pts()
                    .into_iter()
                    .map(|name| dir_rec(&format!("/pts/{name}"), &name, NodeKind::Symlink))
                    .collect();
                Ok(self.insert_handle(
                    String::from("/pts"),
                    DevHandleKind::Directory(entries),
                    0,
                    0,
                    0o755,
                ))
            }
            ["pts", name] => {
                let target = format!("/scheme/pty/{name}");
                self.open_symlink(&format!("/pts/{name}"), target, flags, path)
            }
            ["shm"] => {
                if (flags & O_NOFOLLOW) != 0 && (flags & O_SYMLINK) != 0 {
                    // Opening a directory with O_SYMLINK still yields the directory.
                }
                check_readonly_open_flags(NodeKind::Directory, flags, path)?;
                let entries = self
                    .shm
                    .keys()
                    .map(|name| dir_rec(&format!("/shm/{name}"), name, NodeKind::Regular))
                    .collect();
                Ok(self.insert_handle(
                    String::from("/shm"),
                    DevHandleKind::Directory(entries),
                    0,
                    0,
                    0o1777,
                ))
            }
            ["shm", name] => self.open_shm_file(name, flags, path, caller),
            ["dri"] => {
                check_readonly_open_flags(NodeKind::Directory, flags, path)?;
                Ok(self.insert_handle(
                    String::from("/dri"),
                    DevHandleKind::Directory(Vec::new()),
                    0,
                    0,
                    0o755,
                ))
            }
            ["input"] => {
                check_readonly_open_flags(NodeKind::Directory, flags, path)?;
                Ok(self.insert_handle(
                    String::from("/input"),
                    DevHandleKind::Directory(Vec::new()),
                    0,
                    0,
                    0o755,
                ))
            }
            _ => Err(FsError::NotFound),
        }
    }

    fn close(&mut self, id: HandleId) {
        let _ = self.handles.remove(id);
    }

    fn read(&mut self, id: HandleId, offset: u64, buf: &mut [u8]) -> Result<usize, FsError> {
        let kind = self.handles.get(id)?.kind.clone();
        match kind {
            DevHandleKind::Directory(_) => Err(FsError::IsDirectory),
            DevHandleKind::Symlink(target) => Ok(read_slice_at(target.as_bytes(), offset, buf)),
            DevHandleKind::Null => Ok(0),
            DevHandleKind::Zero | DevHandleKind::Full => {
                buf.fill(0);
                Ok(buf.len())
            }
            DevHandleKind::Random => self.backend.fill_random(buf),
            DevHandleKind::ShmFile { name, readable, .. } => {
                if !readable {
                    return Err(FsError::BadHandle);
                }
                let file = self.shm.get(&name).ok_or(FsError::NotFound)?;
                Ok(read_slice_at(&file.data, offset, buf))
            }
        }
    }

    fn write(&mut self, id: HandleId, offset: u64, buf: &[u8]) -> Result<usize, FsError> {
        let kind = self.handles.get(id)?.kind.clone();
        match kind {
            DevHandleKind::Directory(_) => Err(FsError::IsDirectory),
            DevHandleKind::Symlink(_) => Err(FsError::BadHandle),
            DevHandleKind::Null | DevHandleKind::Zero | DevHandleKind::Random => Ok(buf.len()),
            DevHandleKind::Full => Err(FsError::NoSpace),
            DevHandleKind::ShmFile { name, writable, .. } => {
                if !writable {
                    return Err(FsError::BadHandle);
                }
                let file = self.shm.get_mut(&name).ok_or(FsError::NotFound)?;
                let start = usize::try_from(offset).map_err(|_| FsError::NoSpace)?;
                let end = start.checked_add(buf.len()).ok_or(FsError::NoSpace)?;
                if end > SHM_MAX_FILE_BYTES {
                    return Err(FsError::NoSpace);
                }
                if end > file.data.len() {
                    file.data.resize(end, 0);
                }
                file.data[start..end].copy_from_slice(buf);
                Ok(buf.len())
            }
        }
    }

    fn truncate(&mut self, id: HandleId, len: u64) -> Result<(), FsError> {
        let kind = self.handles.get(id)?.kind.clone();
        match kind {
            DevHandleKind::ShmFile { name, writable, .. } => {
                if !writable {
                    return Err(FsError::InvalidArgument);
                }
                let new_len = usize::try_from(len).map_err(|_| FsError::NoSpace)?;
                if new_len > SHM_MAX_FILE_BYTES {
                    return Err(FsError::NoSpace);
                }
                let file = self.shm.get_mut(&name).ok_or(FsError::NotFound)?;
                file.data.resize(new_len, 0);
                Ok(())
            }
            _ => Err(FsError::ReadOnly),
        }
    }

    fn unlink(
        &mut self,
        dirfd: HandleId,
        path: &str,
        _flags: usize,
        caller: Caller,
    ) -> Result<(), FsError> {
        let base = self.path(dirfd)?.to_owned();
        let full = join_relative_path(&base, path)?;
        let Some(name) = full.strip_prefix("/shm/") else {
            return Err(FsError::ReadOnly);
        };
        if name.is_empty() || name.contains('/') {
            return Err(FsError::NotFound);
        }
        let file = self.shm.get(name).ok_or(FsError::NotFound)?;
        // `/dev/shm` carries the sticky bit (0o1777): only root or the file
        // owner may unlink an entry.
        if caller.uid != 0 && caller.uid != file.uid {
            return Err(FsError::NotPermitted);
        }
        self.shm.remove(name);
        Ok(())
    }

    fn path(&self, id: HandleId) -> Result<&str, FsError> {
        Ok(&self.handles.get(id)?.path)
    }

    fn stat(&self, id: HandleId) -> Result<Stat, FsError> {
        let h = self.handles.get(id)?;
        let ino = synthetic_inode(DEVFS_SALT, &h.path);
        let (kind, size, uid, gid, perm) = match &h.kind {
            DevHandleKind::Directory(_) => (NodeKind::Directory, 0, h.uid, h.gid, h.perm),
            DevHandleKind::Symlink(target) => {
                (NodeKind::Symlink, target.len() as u64, h.uid, h.gid, h.perm)
            }
            DevHandleKind::Null
            | DevHandleKind::Zero
            | DevHandleKind::Full
            | DevHandleKind::Random => (NodeKind::CharDevice, 0, h.uid, h.gid, h.perm),
            DevHandleKind::ShmFile { name, .. } => {
                let f = self.shm.get(name);
                let sz = f.map_or(0, |f| f.data.len() as u64);
                let u = f.map_or(h.uid, |f| f.uid);
                let g = f.map_or(h.gid, |f| f.gid);
                let p = f.map_or(h.perm, |f| f.perm);
                (NodeKind::Regular, sz, u, g, p)
            }
        };
        Ok(make_stat(ino, kind, perm, uid, gid, size))
    }

    fn statvfs(&self, id: HandleId) -> Result<StatVfs, FsError> {
        let _ = self.handles.get(id)?;
        let used: u64 = self.shm.values().map(|f| f.data.len() as u64).sum();
        let total_blocks = (SHM_MAX_FILE_BYTES as u64) / 4096;
        let used_blocks = used.div_ceil(4096);
        let free_blocks = total_blocks.saturating_sub(used_blocks);
        Ok(StatVfs {
            f_bsize: 4096,
            f_blocks: total_blocks,
            f_bfree: free_blocks,
            f_bavail: free_blocks,
        })
    }

    fn entries(&self, id: HandleId) -> Result<Vec<DirRecord>, FsError> {
        let h = self.handles.get(id)?;
        match &h.kind {
            DevHandleKind::Directory(entries) => Ok(entries.clone()),
            _ => Err(FsError::NotDirectory),
        }
    }
}

fn dir_rec(full_path: &str, name: &str, kind: NodeKind) -> DirRecord {
    DirRecord {
        ino: synthetic_inode(DEVFS_SALT, full_path),
        name: name.to_owned(),
        kind,
    }
}

fn check_perm(
    uid: u32,
    gid: u32,
    perm: u16,
    caller: Caller,
    want_read: bool,
    want_write: bool,
) -> Result<(), FsError> {
    if caller.uid == 0 {
        return Ok(());
    }
    let shift = if caller.uid == uid {
        6
    } else if caller.gid == gid {
        3
    } else {
        0
    };
    let bits = (perm >> shift) & 0o7;
    if want_read && (bits & 0o4) == 0 {
        return Err(FsError::PermissionDenied);
    }
    if want_write && (bits & 0o2) == 0 {
        return Err(FsError::PermissionDenied);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use syscall::flag::O_RDWR;

    #[test]
    fn null_zero_full_and_random_behave_per_spec() {
        let mut fs = DevFs::new(MockDevBackend::default());
        let caller = Caller::new(10, 1000, 1000);

        let null_fd = fs.open("null", O_RDWR, caller).expect("null");
        let mut buf = [0xaa; 4];
        assert_eq!(fs.read(null_fd, 0, &mut buf).expect("read null"), 0);
        assert_eq!(fs.write(null_fd, 0, b"hello").expect("write null"), 5);

        let zero_fd = fs.open("zero", O_RDWR, caller).expect("zero");
        assert_eq!(fs.read(zero_fd, 0, &mut buf).expect("read zero"), 4);
        assert_eq!(buf, [0; 4]);
        assert_eq!(fs.write(zero_fd, 0, b"drop").expect("write zero"), 4);

        let full_fd = fs.open("full", O_RDWR, caller).expect("full");
        buf = [0xff; 4];
        assert_eq!(fs.read(full_fd, 0, &mut buf).expect("read full"), 4);
        assert_eq!(buf, [0; 4]);
        assert_eq!(
            fs.write(full_fd, 0, b"x").expect_err("enospc"),
            FsError::NoSpace
        );

        let rand_fd = fs.open("urandom", O_RDONLY, caller).expect("urandom");
        assert_eq!(fs.read(rand_fd, 0, &mut buf).expect("read rand"), 4);
        assert_ne!(buf, [0; 4]);
    }

    #[test]
    fn shm_supports_create_write_truncate_and_sticky_unlink() {
        let mut fs = DevFs::new(MockDevBackend::default());
        let alice = Caller::new(10, 1000, 1000);
        let bob = Caller::new(11, 2000, 2000);

        let fd = fs
            .open("shm/wayland-0", O_RDWR | O_CREAT | O_EXCL | 0o600, alice)
            .expect("create shm");
        assert_eq!(fs.write(fd, 0, b"shm-payload").expect("write"), 11);

        let mut out = [0u8; 16];
        let n = fs.read(fd, 0, &mut out).expect("read");
        assert_eq!(&out[..n], b"shm-payload");

        fs.truncate(fd, 3).expect("truncate");
        assert_eq!(fs.stat(fd).expect("stat").st_size, 3);

        // Bob cannot open or unlink Alice's 0600 file in sticky /dev/shm.
        assert_eq!(
            fs.open("shm/wayland-0", O_RDONLY, bob).expect_err("eacces"),
            FsError::PermissionDenied
        );
        let root = fs.open("/", O_RDONLY | O_DIRECTORY, bob).expect("root");
        assert_eq!(
            fs.unlink(root, "shm/wayland-0", 0, bob).expect_err("eperm"),
            FsError::NotPermitted
        );

        // Alice can unlink her own entry.
        fs.unlink(root, "shm/wayland-0", 0, alice).expect("unlink");
        assert_eq!(
            fs.open("shm/wayland-0", O_RDONLY, alice).expect_err("gone"),
            FsError::NotFound
        );
    }

    #[test]
    fn fd_and_stdio_symlinks_redirect_to_proc_self_fd() {
        let mut fs = DevFs::new(MockDevBackend::default());
        let caller = Caller::root();

        let stdin = fs
            .open("stdin", O_SYMLINK | O_RDONLY, caller)
            .expect("stdin");
        let mut buf = [0u8; 32];
        let n = fs.read(stdin, 0, &mut buf).expect("read");
        assert_eq!(&buf[..n], b"/proc/self/fd/0");

        let fd3 = fs.open("fd/3", O_SYMLINK | O_RDONLY, caller).expect("fd/3");
        let n = fs.read(fd3, 0, &mut buf).expect("read");
        assert_eq!(&buf[..n], b"/proc/self/fd/3");

        assert_eq!(
            fs.open("stdin", O_RDONLY, caller).expect_err("exdev"),
            FsError::CrossSchemeSymlink
        );
    }
}
