//! Shared virtual filesystem primitives, handle table, and error mapping for
//! `procfsd`, `sysfsd`, and `devfsd`.

use std::collections::BTreeMap;

use syscall::data::{Stat, StatVfs};
use syscall::dirent::DirentKind;
use syscall::error::{
    EACCES, EAGAIN, EBADF, EBUSY, EEXIST, EINVAL, EISDIR, ELOOP, ENOENT, ENOSPC, ENOTDIR, ENOTTY,
    EOPNOTSUPP, EPERM, EROFS, EXDEV,
};
use syscall::flag::{
    EventFlags, MODE_CHR, MODE_DIR, MODE_FILE, MODE_SYMLINK, MapFlags, O_ACCMODE, O_CREAT,
    O_DIRECTORY, O_EXCL, O_NOFOLLOW, O_RDONLY, O_STAT, O_SYMLINK, O_TRUNC, O_WRONLY,
};
use thiserror::Error;

/// Opaque handle identifier returned by [`VirtualFs::open`].
pub type HandleId = usize;

/// Effective identity of the process/thread issuing a scheme call.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Caller {
    /// Calling process ID (thread group ID).
    pub pid: usize,
    /// Calling thread ID (equals `pid` for the thread-group leader).
    pub tid: usize,
    /// Calling effective user ID.
    pub uid: u32,
    /// Calling effective group ID.
    pub gid: u32,
}

impl Caller {
    /// Returns a privileged root caller (`pid = 1, tid = 1, uid = 0, gid = 0`).
    #[must_use]
    pub const fn root() -> Self {
        Self {
            pid: 1,
            tid: 1,
            uid: 0,
            gid: 0,
        }
    }

    /// Creates a caller with explicit `pid`, `uid`, and `gid` (`tid = pid`).
    #[must_use]
    pub const fn new(pid: usize, uid: u32, gid: u32) -> Self {
        Self {
            pid,
            tid: pid,
            uid,
            gid,
        }
    }

    /// Creates a caller with explicit `pid`, `tid`, `uid`, and `gid`.
    #[must_use]
    pub const fn with_tid(pid: usize, tid: usize, uid: u32, gid: u32) -> Self {
        Self { pid, tid, uid, gid }
    }
}

/// Typed errors produced by virtual filesystem implementations.
#[derive(Clone, Debug, PartialEq, Eq, Error)]
#[non_exhaustive]
pub enum FsError {
    /// Path or handle does not exist (`ENOENT`).
    #[error("no such file or directory")]
    NotFound,
    /// Invalid or closed handle (`EBADF`).
    #[error("bad file descriptor")]
    BadHandle,
    /// Caller lacks permission to open or mutate the target (`EACCES`).
    #[error("permission denied")]
    PermissionDenied,
    /// Operation requires privilege (`EPERM`).
    #[error("operation not permitted")]
    NotPermitted,
    /// Path component or target is not a directory (`ENOTDIR`).
    #[error("not a directory")]
    NotDirectory,
    /// Target is a directory where a non-directory was required (`EISDIR`).
    #[error("is a directory")]
    IsDirectory,
    /// Entry already exists (`EEXIST`).
    #[error("file exists")]
    AlreadyExists,
    /// Target filesystem or node is read-only (`EROFS`).
    #[error("read-only file system")]
    ReadOnly,
    /// Device or backing store has no space left (`ENOSPC`, e.g. `/dev/full`).
    #[error("no space left on device")]
    NoSpace,
    /// Cross-scheme symlink must be resolved by the caller (`EXDEV`).
    #[error("cross-scheme symlink redirect")]
    CrossSchemeSymlink,
    /// `O_NOFOLLOW` encountered a symbolic link (`ELOOP`).
    #[error("too many levels of symbolic links")]
    SymlinkLoop,
    /// Invalid argument or flags (`EINVAL`).
    #[error("invalid argument")]
    InvalidArgument,
    /// Operation not supported by this virtual filesystem (`EOPNOTSUPP`).
    #[error("operation not supported")]
    Unsupported,
    /// Resource is busy (for example resizing a mapped shared-memory buffer, `EBUSY`).
    #[error("device or resource busy")]
    Busy,
    /// Non-blocking operation would block (`EAGAIN`).
    #[error("resource temporarily unavailable")]
    WouldBlock,
    /// Unsupported ioctl for this descriptor (`ENOTTY`).
    #[error("inappropriate ioctl for device")]
    NotTty,
}

impl FsError {
    /// Converts this typed error to the corresponding Redox/POSIX errno.
    #[must_use]
    pub const fn errno(&self) -> i32 {
        match self {
            Self::NotFound => ENOENT,
            Self::BadHandle => EBADF,
            Self::PermissionDenied => EACCES,
            Self::NotPermitted => EPERM,
            Self::NotDirectory => ENOTDIR,
            Self::IsDirectory => EISDIR,
            Self::AlreadyExists => EEXIST,
            Self::ReadOnly => EROFS,
            Self::NoSpace => ENOSPC,
            Self::CrossSchemeSymlink => EXDEV,
            Self::SymlinkLoop => ELOOP,
            Self::InvalidArgument => EINVAL,
            Self::Unsupported => EOPNOTSUPP,
            Self::Busy => EBUSY,
            Self::WouldBlock => EAGAIN,
            Self::NotTty => ENOTTY,
        }
    }
}

/// Kind of virtual filesystem node.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NodeKind {
    /// Regular pseudo-file (bytes read from snapshot or in-memory store).
    Regular,
    /// Directory containing named child entries.
    Directory,
    /// Symbolic link whose bytes are the target path.
    Symlink,
    /// Character device node.
    CharDevice,
}

impl NodeKind {
    /// Returns the Redox `st_mode` file-type bits for this node kind.
    #[must_use]
    pub const fn mode_type(self) -> u16 {
        match self {
            Self::Regular => MODE_FILE,
            Self::Directory => MODE_DIR,
            Self::Symlink => MODE_SYMLINK,
            Self::CharDevice => MODE_CHR,
        }
    }

    /// Returns the Redox `DirentKind` for `getdents`.
    #[must_use]
    pub const fn dirent_kind(self) -> DirentKind {
        match self {
            Self::Regular => DirentKind::Regular,
            Self::Directory => DirentKind::Directory,
            Self::Symlink => DirentKind::Symlink,
            Self::CharDevice => DirentKind::CharDev,
        }
    }
}

/// One directory entry returned by [`VirtualFs::entries`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DirRecord {
    /// Stable synthetic inode number.
    pub ino: u64,
    /// Entry name (single path component).
    pub name: String,
    /// Entry file type.
    pub kind: NodeKind,
}

/// Common interface implemented by `procfsd`, `sysfsd`, and `devfsd` so the
/// Redox `SchemeSync` adapter and host tests share one code path.
pub trait VirtualFs {
    /// Scheme name (e.g. `"procfs"`, `"sysfs"`, `"dev"`).
    fn scheme_name(&self) -> &str;

    /// Opens the scheme root directory handle.
    ///
    /// # Errors
    ///
    /// Returns [`FsError`] if the root handle cannot be allocated.
    fn open_root(&mut self) -> Result<HandleId, FsError>;

    /// Opens `path` relative to the scheme root with Redox `flags` as `caller`.
    ///
    /// # Errors
    ///
    /// Returns [`FsError`] for missing paths, permission failures, invalid
    /// directory/file flag mismatches, or cross-scheme symlink redirects
    /// ([`FsError::CrossSchemeSymlink`]).
    fn open(&mut self, path: &str, flags: usize, caller: Caller) -> Result<HandleId, FsError>;

    /// Opens `path` relative to an existing directory handle `dirfd`.
    ///
    /// # Errors
    ///
    /// Returns [`FsError`] if `dirfd` is invalid or opening fails.
    fn open_relative(
        &mut self,
        dirfd: HandleId,
        path: &str,
        flags: usize,
        caller: Caller,
    ) -> Result<HandleId, FsError> {
        let base = self.path(dirfd)?.to_owned();
        let joined = join_relative_path(&base, path)?;
        self.open(&joined, flags, caller)
    }

    /// Releases an open handle.
    fn close(&mut self, id: HandleId);

    /// Reads bytes from handle `id` starting at `offset`.
    ///
    /// # Errors
    ///
    /// Returns [`FsError::BadHandle`], [`FsError::IsDirectory`], or backend
    /// errors.
    fn read(&mut self, id: HandleId, offset: u64, buf: &mut [u8]) -> Result<usize, FsError>;

    /// Reads bytes from handle `id` starting at `offset` honoring `fcntl_flags`.
    ///
    /// # Errors
    ///
    /// Returns the same errors as [`Self::read`], or [`FsError::WouldBlock`] for
    /// non-blocking event devices when no events are queued.
    fn read_with_flags(
        &mut self,
        id: HandleId,
        offset: u64,
        buf: &mut [u8],
        fcntl_flags: u32,
    ) -> Result<usize, FsError> {
        let _ = fcntl_flags;
        self.read(id, offset, buf)
    }

    /// Writes bytes to handle `id` starting at `offset`.
    ///
    /// # Errors
    ///
    /// Returns [`FsError::ReadOnly`] on read-only virtual filesystems,
    /// [`FsError::NoSpace`] on `/dev/full`, or [`FsError::BadHandle`].
    fn write(&mut self, id: HandleId, offset: u64, buf: &[u8]) -> Result<usize, FsError>;

    /// Handles a scheme `call()` request (such as forwarded Linux `EVIOC*`
    /// ioctls) on handle `id`.
    ///
    /// # Errors
    ///
    /// Returns [`FsError::Unsupported`] unless the handle implements `call()`.
    fn call(
        &mut self,
        id: HandleId,
        payload: &mut [u8],
        metadata: &[u64],
        caller: Caller,
    ) -> Result<usize, FsError> {
        let _ = (id, payload, metadata, caller);
        Err(FsError::Unsupported)
    }

    /// Polls readiness flags (`EVENT_READ` / `EVENT_WRITE`) for handle `id`.
    ///
    /// # Errors
    ///
    /// Returns [`FsError::NotPermitted`] for descriptors that are always ready.
    fn fevent(&mut self, id: HandleId, flags: EventFlags) -> Result<EventFlags, FsError> {
        let _ = (id, flags);
        Err(FsError::NotPermitted)
    }

    /// Writes bytes to handle `id` honoring `fcntl_flags` (such as `O_APPEND`).
    ///
    /// # Errors
    ///
    /// Returns the same errors as [`Self::write`].
    fn write_with_flags(
        &mut self,
        id: HandleId,
        offset: u64,
        buf: &[u8],
        fcntl_flags: u32,
    ) -> Result<usize, FsError> {
        let _ = fcntl_flags;
        self.write(id, offset, buf)
    }

    /// Returns `true` when handle `id` honors `O_APPEND` writes so the kernel
    /// updates its file cursor to `fsize` after appending.
    fn supports_append(&self, id: HandleId) -> bool {
        let _ = id;
        false
    }

    /// Prepares a page-aligned backing address for `mmap(2)` (`MmapPrep`).
    ///
    /// # Errors
    ///
    /// Returns [`FsError::Unsupported`] unless the handle supports memory
    /// mapping (for example `/dev/shm` files).
    fn mmap_prep(
        &mut self,
        id: HandleId,
        offset: u64,
        size: usize,
        flags: MapFlags,
    ) -> Result<usize, FsError> {
        let _ = (id, offset, size, flags);
        Err(FsError::Unsupported)
    }

    /// Releases a previously prepared mapping for handle `id`.
    ///
    /// # Errors
    ///
    /// Returns [`FsError::BadHandle`] if `id` is unknown.
    fn munmap(&mut self, id: HandleId, offset: u64, size: usize) -> Result<(), FsError> {
        let _ = (id, offset, size);
        Ok(())
    }

    /// Resizes an open file handle (`ftruncate`).
    ///
    /// # Errors
    ///
    /// Returns [`FsError::ReadOnly`] unless the handle supports truncation.
    fn truncate(&mut self, id: HandleId, len: u64) -> Result<(), FsError> {
        let _ = (id, len);
        Err(FsError::ReadOnly)
    }

    /// Removes a file or directory relative to `dirfd` (`unlinkat`).
    ///
    /// # Errors
    ///
    /// Returns [`FsError::ReadOnly`] unless the virtual filesystem supports
    /// unlinking (for example `/dev/shm`).
    fn unlink(
        &mut self,
        dirfd: HandleId,
        path: &str,
        flags: usize,
        caller: Caller,
    ) -> Result<(), FsError> {
        let _ = (dirfd, path, flags, caller);
        Err(FsError::ReadOnly)
    }

    /// Returns the normalized scheme-relative path (starting with `"/"`) for `id`.
    ///
    /// # Errors
    ///
    /// Returns [`FsError::BadHandle`] if `id` is closed.
    fn path(&self, id: HandleId) -> Result<&str, FsError>;

    /// Populates a Redox `Stat` structure for handle `id`.
    ///
    /// # Errors
    ///
    /// Returns [`FsError::BadHandle`] if `id` is closed.
    fn stat(&self, id: HandleId) -> Result<Stat, FsError>;

    /// Returns filesystem geometry for `fstatvfs`.
    ///
    /// # Errors
    ///
    /// Returns [`FsError::BadHandle`] if `id` is closed.
    fn statvfs(&self, id: HandleId) -> Result<StatVfs, FsError> {
        let _ = self.stat(id)?;
        Ok(StatVfs {
            f_bsize: 4096,
            f_blocks: 0,
            f_bfree: 0,
            f_bavail: 0,
        })
    }

    /// Returns directory entries for directory handle `id`.
    ///
    /// # Errors
    ///
    /// Returns [`FsError::BadHandle`] or [`FsError::NotDirectory`].
    fn entries(&self, id: HandleId) -> Result<Vec<DirRecord>, FsError>;

    /// Returns an optional external event file descriptor (for example
    /// `/scheme/input/consumer`) that the scheme event loop should watch for
    /// `EVENT_READ` readiness alongside the scheme socket.
    fn external_event_fd(&mut self) -> Option<usize> {
        None
    }

    /// Polls any external event sources (such as `/scheme/input/consumer`) and
    /// enqueues translated events into open handles.
    fn poll_external_events(&mut self) {}

    /// Drains handle IDs that newly received readable data and require an
    /// `EVENT_READ` readiness notification (`Response::post_fevent`) to wake
    /// sleeping `poll`/`ppoll`/`epoll` waiters.
    fn drain_readable_notifications(&mut self) -> Vec<HandleId> {
        Vec::new()
    }
}

/// Allocates monotonically increasing handle IDs backed by a `BTreeMap`.
#[derive(Debug)]
pub struct HandleTable<T> {
    next_id: HandleId,
    entries: BTreeMap<HandleId, T>,
}

impl<T> Default for HandleTable<T> {
    fn default() -> Self {
        Self {
            next_id: 1,
            entries: BTreeMap::new(),
        }
    }
}

impl<T> HandleTable<T> {
    /// Creates an empty handle table.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Inserts a new handle and returns its [`HandleId`].
    pub fn insert(&mut self, value: T) -> HandleId {
        let id = self.next_id;
        self.next_id = self.next_id.wrapping_add(1).max(1);
        while self.entries.contains_key(&self.next_id) {
            self.next_id = self.next_id.wrapping_add(1).max(1);
        }
        self.entries.insert(id, value);
        id
    }

    /// Returns a shared reference to handle `id`.
    ///
    /// # Errors
    ///
    /// Returns [`FsError::BadHandle`] if `id` is not open.
    pub fn get(&self, id: HandleId) -> Result<&T, FsError> {
        self.entries.get(&id).ok_or(FsError::BadHandle)
    }

    /// Returns a mutable reference to handle `id`.
    ///
    /// # Errors
    ///
    /// Returns [`FsError::BadHandle`] if `id` is not open.
    pub fn get_mut(&mut self, id: HandleId) -> Result<&mut T, FsError> {
        self.entries.get_mut(&id).ok_or(FsError::BadHandle)
    }

    /// Removes and returns handle `id`, if present.
    pub fn remove(&mut self, id: HandleId) -> Option<T> {
        self.entries.remove(&id)
    }

    /// Iterates mutably over all currently open handles.
    pub fn values_mut(&mut self) -> impl Iterator<Item = &mut T> {
        self.entries.values_mut()
    }

    /// Iterates mutably over `(id, handle)` pairs for all currently open handles.
    pub fn iter_mut(&mut self) -> impl Iterator<Item = (&HandleId, &mut T)> {
        self.entries.iter_mut()
    }
}

/// Joins a base directory path (like `"/"` or `"/12"`) with a relative path
/// component, normalizing `.` and `..` without escaping `"/"`.
///
/// # Errors
///
/// Returns [`FsError::InvalidArgument`] if the input contains embedded NUL bytes.
pub fn join_relative_path(base: &str, rel: &str) -> Result<String, FsError> {
    if rel.as_bytes().contains(&0) {
        return Err(FsError::InvalidArgument);
    }
    let combined = if rel.is_empty() {
        base.to_owned()
    } else if rel.starts_with('/') {
        rel.to_owned()
    } else if base == "/" || base.is_empty() {
        format!("/{rel}")
    } else {
        format!("{}/{}", base.trim_end_matches('/'), rel)
    };
    normalize_scheme_path(&combined)
}

/// Normalizes a scheme path to a canonical form starting with `"/"` and
/// containing no redundant slashes, `.`, or `..` segments.
///
/// # Errors
///
/// Returns [`FsError::InvalidArgument`] if `path` contains a NUL byte.
pub fn normalize_scheme_path(path: &str) -> Result<String, FsError> {
    if path.as_bytes().contains(&0) {
        return Err(FsError::InvalidArgument);
    }
    let mut parts: Vec<&str> = Vec::new();
    for seg in path.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                let _ = parts.pop();
            }
            other => parts.push(other),
        }
    }
    if parts.is_empty() {
        Ok(String::from("/"))
    } else {
        Ok(format!("/{}", parts.join("/")))
    }
}

/// Computes a deterministic 64-bit FNV-1a synthetic inode number for `path`.
#[must_use]
pub fn synthetic_inode(scheme_salt: u64, path: &str) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325 ^ scheme_salt;
    for byte in path.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash.max(2)
}

/// Builds a Redox `Stat` record for a synthetic virtual filesystem node.
#[must_use]
pub fn make_stat(ino: u64, kind: NodeKind, perm: u16, uid: u32, gid: u32, size: u64) -> Stat {
    Stat {
        st_dev: 0,
        st_ino: ino,
        st_mode: kind.mode_type() | (perm & 0o7777),
        st_nlink: if kind == NodeKind::Directory { 2 } else { 1 },
        st_uid: uid,
        st_gid: gid,
        st_size: size,
        st_blksize: 4096,
        st_blocks: size.div_ceil(512),
        ..Default::default()
    }
}

/// Validates POSIX/Redox open flags against a read-only virtual node of `kind`.
///
/// # Errors
///
/// Returns:
/// - [`FsError::CrossSchemeSymlink`] when opening a symlink without
///   `O_SYMLINK`, `O_STAT`, or `O_NOFOLLOW`.
/// - [`FsError::SymlinkLoop`] when `O_NOFOLLOW` is passed without `O_STAT` or
///   `O_SYMLINK` on a symlink.
/// - [`FsError::ReadOnly`] when write/create/truncate flags are passed on a
///   read-only node.
/// - [`FsError::IsDirectory`] / [`FsError::NotDirectory`] on directory flag
///   mismatches.
pub fn check_readonly_open_flags(
    kind: NodeKind,
    flags: usize,
    raw_path: &str,
) -> Result<(), FsError> {
    let is_stat = (flags & O_STAT) != 0;
    let is_symlink_open = (flags & O_SYMLINK) != 0;
    let is_nofollow = (flags & O_NOFOLLOW) != 0;
    let wants_dir = (flags & O_DIRECTORY) != 0 || raw_path.ends_with('/');
    let accmode = flags & O_ACCMODE;
    let wants_write = accmode == O_WRONLY
        || (accmode != O_RDONLY && accmode != 0)
        || (flags & (O_CREAT | O_TRUNC | O_EXCL)) != 0;

    if kind == NodeKind::Symlink {
        if is_symlink_open || (is_stat && is_nofollow) {
            return Ok(());
        }
        if is_nofollow {
            return Err(FsError::SymlinkLoop);
        }
        return Err(FsError::CrossSchemeSymlink);
    }

    if is_stat {
        if wants_dir && kind != NodeKind::Directory {
            return Err(FsError::NotDirectory);
        }
        return Ok(());
    }

    if wants_write {
        return Err(if kind == NodeKind::Directory {
            FsError::IsDirectory
        } else {
            FsError::ReadOnly
        });
    }

    if wants_dir && kind != NodeKind::Directory {
        return Err(FsError::NotDirectory);
    }

    Ok(())
}

/// Copies a slice of `data` starting at `offset` into `dst`.
#[must_use]
pub fn read_slice_at(data: &[u8], offset: u64, dst: &mut [u8]) -> usize {
    let Ok(start) = usize::try_from(offset) else {
        return 0;
    };
    let Some(avail) = data.get(start..) else {
        return 0;
    };
    let count = avail.len().min(dst.len());
    dst[..count].copy_from_slice(&avail[..count]);
    count
}
