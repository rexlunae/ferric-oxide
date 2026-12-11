use std::time::{SystemTime, UNIX_EPOCH};

use ferric_abi::id::{times_access, Caller, TimesAccess};
use ferric_abi::time::{TimeChange, UTIME_NOW};
use syscall::data::{Stat, TimeSpec};
use syscall::dirent::{DirEntry, DirentBuf, DirentKind};
use syscall::error::{Error, Result, EACCES, EBADF, EINVAL, EISDIR, ENOTDIR, EPERM};
use syscall::flag::{
    MapFlags, F_GETFL, F_SETFL, MODE_PERM, O_ACCMODE, O_APPEND, O_RDONLY, O_RDWR, O_WRONLY,
    PROT_READ, PROT_WRITE,
};
use syscall::{EBADFD, ENOENT};

use crate::fmap::{release_unused, Unmapped};
pub use crate::fmap::{FileMmapInfo, Fmaps};
use crate::{Disk, Node, Transaction, TreePtr, BLOCK_SIZE};

pub trait Resource<D: Disk> {
    fn parent_ptr_opt(&self) -> Option<TreePtr<Node>>;

    fn node_ptr(&self) -> TreePtr<Node>;

    fn uid(&self) -> u32;

    fn set_path(&mut self, path: &str);

    fn read(
        &mut self,
        fmaps: &mut Fmaps,
        buf: &mut [u8],
        offset: u64,
        tx: &mut Transaction<D>,
    ) -> Result<usize>;

    fn write(
        &mut self,
        fmaps: &mut Fmaps,
        buf: &[u8],
        offset: u64,
        tx: &mut Transaction<D>,
    ) -> Result<usize>;

    fn fsize(&mut self, tx: &mut Transaction<D>) -> Result<u64>;

    fn fmap(
        &mut self,
        fmaps: &mut Fmaps,
        flags: MapFlags,
        size: usize,
        offset: u64,
        tx: &mut Transaction<D>,
    ) -> Result<usize>;

    /// Ferric Oxide: `writes_back` says the mapping going away was shared and writable
    /// (the kernel's `MunmapFlags::NEEDS_SYNC`).
    fn funmap(
        &mut self,
        fmaps: &mut Fmaps,
        offset: u64,
        size: usize,
        writes_back: bool,
        tx: &mut Transaction<D>,
    ) -> Result<()>;

    fn fchmod(&mut self, mode: u16, tx: &mut Transaction<D>) -> Result<()> {
        let mut node = tx.read_tree(self.node_ptr())?;

        if node.data().uid() == self.uid() || self.uid() == 0 {
            let old_mode = node.data().mode();
            let new_mode = (old_mode & !MODE_PERM) | (mode & MODE_PERM);
            if old_mode != new_mode {
                node.data_mut().set_mode(new_mode);
                tx.sync_tree(node)?;
            }

            Ok(())
        } else {
            Err(Error::new(EPERM))
        }
    }

    fn fchown(&mut self, uid: u32, gid: u32, tx: &mut Transaction<D>) -> Result<()> {
        let mut node = tx.read_tree(self.node_ptr())?;

        let old_uid = node.data().uid();
        if old_uid == self.uid() || self.uid() == 0 {
            let mut node_changed = false;

            if uid as i32 != -1 {
                if uid != old_uid {
                    node.data_mut().set_uid(uid);
                    node_changed = true;
                }
            }

            if gid as i32 != -1 {
                let old_gid = node.data().gid();
                if gid != old_gid {
                    node.data_mut().set_gid(gid);
                    node_changed = true;
                }
            }

            if node_changed {
                tx.sync_tree(node)?;
            }

            Ok(())
        } else {
            Err(Error::new(EPERM))
        }
    }

    fn fcntl(&mut self, cmd: usize, arg: usize) -> Result<usize>;

    fn path(&self) -> &str;

    fn redox_path(&self) -> redox_path::RedoxReference<'_> {
        // SAFETY: paths already stored is assumed to be valid
        unsafe { redox_path::RedoxReference::new_unchecked(self.path()) }
    }

    fn stat(&self, stat: &mut Stat, tx: &mut Transaction<D>) -> Result<()> {
        let node = tx.read_tree(self.node_ptr())?;

        let ctime = node.data().ctime();
        let mtime = node.data().mtime();
        let atime = node.data().atime();
        *stat = Stat {
            st_dev: 0, // TODO
            st_ino: node.id() as u64,
            st_mode: node.data().mode(),
            st_nlink: node.data().links(),
            st_uid: node.data().uid(),
            st_gid: node.data().gid(),
            st_size: node.data().size(),
            st_blksize: 512,
            // Blocks is in 512 byte blocks, not in our block size
            st_blocks: node.data().blocks() * (BLOCK_SIZE / 512),
            st_mtime: mtime.0,
            st_mtime_nsec: mtime.1,
            st_atime: atime.0,
            st_atime_nsec: atime.1,
            st_ctime: ctime.0,
            st_ctime_nsec: ctime.1,
        };

        Ok(())
    }

    fn sync(&mut self, fmaps: &mut Fmaps, tx: &mut Transaction<D>) -> Result<()>;

    fn truncate(&mut self, len: u64, tx: &mut Transaction<D>) -> Result<()>;

    fn utimens(
        &mut self,
        times: &[TimeSpec],
        caller: Caller,
        tx: &mut Transaction<D>,
    ) -> Result<()> {
        let [atime_ts, mtime_ts] = match times {
            [] => [
                TimeSpec {
                    tv_sec: 0,
                    tv_nsec: UTIME_NOW as i32,
                },
                TimeSpec {
                    tv_sec: 0,
                    tv_nsec: UTIME_NOW as i32,
                },
            ],
            &[atime, mtime] => [atime, mtime],
            _ => return Err(Error::new(EINVAL)),
        };
        let accessed = TimeChange::from_timespec(atime_ts.tv_sec, i64::from(atime_ts.tv_nsec))
            .map_err(|_| Error::new(EINVAL))?;
        let modified = TimeChange::from_timespec(mtime_ts.tv_sec, i64::from(mtime_ts.tv_nsec))
            .map_err(|_| Error::new(EINVAL))?;

        let mut node = tx.read_tree(self.node_ptr())?;
        match times_access(caller, node.data().uid(), accessed, modified) {
            TimesAccess::Permitted => {}
            TimesAccess::NeedsWrite => {
                if !node
                    .data()
                    .permission(caller.uid, caller.gid, Node::MODE_WRITE)
                {
                    return Err(Error::new(EACCES));
                }
            }
            TimesAccess::NotOwner => return Err(Error::new(EPERM)),
        }
        if (accessed, modified) == (TimeChange::Omit, TimeChange::Omit) {
            return Ok(());
        }

        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default();
        // RedoxFS stores timestamps as unsigned seconds since the Unix epoch;
        // reject pre-1970 timestamps with EINVAL rather than clamping or
        // wrapping into unsigned values that break chronological comparisons
        // and host FUSE `SystemTime` conversions.
        let resolve = |change: TimeChange| -> Result<Option<(u64, u32)>> {
            match change {
                TimeChange::Now => Ok(Some((now.as_secs(), now.subsec_nanos()))),
                TimeChange::Omit => Ok(None),
                TimeChange::At {
                    seconds,
                    nanoseconds,
                } => {
                    let secs = u64::try_from(seconds).map_err(|_| Error::new(EINVAL))?;
                    Ok(Some((secs, nanoseconds)))
                }
            }
        };
        let resolved_atime = resolve(accessed)?;
        let resolved_mtime = resolve(modified)?;

        let mut node_changed = false;
        if let Some(new_mtime) = resolved_mtime {
            if node.data().mtime() != new_mtime {
                node.data_mut().set_mtime(new_mtime.0, new_mtime.1);
                node_changed = true;
            }
        }
        if let Some(new_atime) = resolved_atime {
            if node.data().atime() != new_atime {
                node.data_mut().set_atime(new_atime.0, new_atime.1);
                node_changed = true;
            }
        }
        if node_changed {
            tx.sync_tree(node)?;
        }
        Ok(())
    }

    fn getdents<'buf>(
        &mut self,
        buf: DirentBuf<&'buf mut [u8]>,
        opaque_offset: u64,
        tx: &mut Transaction<D>,
    ) -> Result<DirentBuf<&'buf mut [u8]>>;
}

pub struct Entry {
    pub node_ptr: TreePtr<Node>,
    pub name: String,
}

pub struct DirResource {
    path: String,
    parent_ptr_opt: Option<TreePtr<Node>>,
    node_ptr: TreePtr<Node>,
    data: Option<Vec<Entry>>,
    uid: u32,
}

impl DirResource {
    pub fn new(
        path: String,
        parent_ptr_opt: Option<TreePtr<Node>>,
        node_ptr: TreePtr<Node>,
        data: Option<Vec<Entry>>,
        uid: u32,
    ) -> DirResource {
        DirResource {
            path,
            parent_ptr_opt,
            node_ptr,
            data,
            uid,
        }
    }
}

impl<D: Disk> Resource<D> for DirResource {
    fn parent_ptr_opt(&self) -> Option<TreePtr<Node>> {
        self.parent_ptr_opt
    }

    fn node_ptr(&self) -> TreePtr<Node> {
        self.node_ptr
    }

    fn uid(&self) -> u32 {
        self.uid
    }

    fn set_path(&mut self, path: &str) {
        self.path = path.to_string();
    }

    fn read(
        &mut self,
        _fmaps: &mut Fmaps,
        _buf: &mut [u8],
        _offset: u64,
        _tx: &mut Transaction<D>,
    ) -> Result<usize> {
        Err(Error::new(EISDIR))
    }

    fn write(
        &mut self,
        _fmaps: &mut Fmaps,
        _buf: &[u8],
        _offset: u64,
        _tx: &mut Transaction<D>,
    ) -> Result<usize> {
        Err(Error::new(EBADF))
    }

    fn fsize(&mut self, _tx: &mut Transaction<D>) -> Result<u64> {
        Ok(self.data.as_ref().ok_or(Error::new(EBADF))?.len() as u64)
    }

    fn fmap(
        &mut self,
        _fmaps: &mut Fmaps,
        _flags: MapFlags,
        _size: usize,
        _offset: u64,
        _tx: &mut Transaction<D>,
    ) -> Result<usize> {
        Err(Error::new(EBADF))
    }
    fn funmap(
        &mut self,
        _fmaps: &mut Fmaps,
        _offset: u64,
        _size: usize,
        _writes_back: bool,
        _tx: &mut Transaction<D>,
    ) -> Result<()> {
        Err(Error::new(EBADF))
    }

    fn fcntl(&mut self, _cmd: usize, _arg: usize) -> Result<usize> {
        Err(Error::new(EBADF))
    }

    fn path(&self) -> &str {
        &self.path
    }

    fn sync(&mut self, _fmaps: &mut Fmaps, _tx: &mut Transaction<D>) -> Result<()> {
        Err(Error::new(EBADF))
    }

    fn truncate(&mut self, _len: u64, _tx: &mut Transaction<D>) -> Result<()> {
        Err(Error::new(EBADF))
    }

    fn getdents<'buf>(
        &mut self,
        mut buf: DirentBuf<&'buf mut [u8]>,
        opaque_offset: u64,
        tx: &mut Transaction<D>,
    ) -> Result<DirentBuf<&'buf mut [u8]>> {
        match &self.data {
            Some(data) => {
                let opaque_offset = opaque_offset as usize;
                for (idx, entry) in data.iter().enumerate().skip(opaque_offset) {
                    let child = match tx.read_tree(entry.node_ptr) {
                        Ok(r) => r,
                        Err(Error { errno: ENOENT }) => continue,
                        Err(err) => return Err(err),
                    };
                    let result = buf.entry(DirEntry {
                        inode: child.id() as u64,
                        next_opaque_id: idx as u64 + 1,
                        name: &entry.name,
                        kind: match child.data().mode() & Node::MODE_TYPE {
                            Node::MODE_DIR => DirentKind::Directory,
                            Node::MODE_FILE => DirentKind::Regular,
                            Node::MODE_SYMLINK => DirentKind::Symlink,
                            Node::MODE_SOCK => DirentKind::Socket,
                            _ => DirentKind::Unspecified,
                        },
                    });
                    if let Err(err) = result {
                        if err.errno == EINVAL && idx > opaque_offset {
                            // POSIX allows partial result of getdents
                            break;
                        } else {
                            return Err(err);
                        }
                    }
                }
                Ok(buf)
            }
            None => Err(Error::new(EBADF)),
        }
    }
}

pub struct FileResource {
    path: String,
    parent_ptr_opt: Option<TreePtr<Node>>,
    node_ptr: TreePtr<Node>,
    flags: usize,
    uid: u32,
}

impl FileResource {
    pub fn new(
        path: String,
        parent_ptr_opt: Option<TreePtr<Node>>,
        node_ptr: TreePtr<Node>,
        flags: usize,
        uid: u32,
    ) -> FileResource {
        FileResource {
            path,
            parent_ptr_opt,
            node_ptr,
            flags,
            uid,
        }
    }
}

impl<D: Disk> Resource<D> for FileResource {
    fn parent_ptr_opt(&self) -> Option<TreePtr<Node>> {
        self.parent_ptr_opt
    }

    fn node_ptr(&self) -> TreePtr<Node> {
        self.node_ptr
    }

    fn uid(&self) -> u32 {
        self.uid
    }

    fn set_path(&mut self, path: &str) {
        self.path = path.to_string();
    }

    fn read(
        &mut self,
        fmaps: &mut Fmaps,
        buf: &mut [u8],
        offset: u64,
        tx: &mut Transaction<D>,
    ) -> Result<usize> {
        if self.flags & O_ACCMODE != O_RDWR && self.flags & O_ACCMODE != O_RDONLY {
            return Err(Error::new(EBADF));
        }
        // Ferric Oxide: reads covered by current mapped ranges come from the mapped buffer,
        // so they see stores through a shared mapping before its funmap writes them back.
        if let Some(fmap_info) = fmaps.get(&self.node_ptr.id()) {
            if let Some(count) = fmap_info.read_cached(self.node_ptr, buf, offset, tx)? {
                return Ok(count);
            }
        }

        let atime = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
        tx.read_node(
            self.node_ptr,
            offset,
            buf,
            atime.as_secs(),
            atime.subsec_nanos(),
        )
    }

    fn write(
        &mut self,
        fmaps: &mut Fmaps,
        buf: &[u8],
        offset: u64,
        tx: &mut Transaction<D>,
    ) -> Result<usize> {
        if self.flags & O_ACCMODE != O_RDWR && self.flags & O_ACCMODE != O_WRONLY {
            return Err(Error::new(EBADF));
        }
        if let Some(fmap_info) = fmaps.get_mut(&self.node_ptr.id()) {
            fmap_info.begin_write();
        }
        let mtime = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
        let (secs, nsecs) = (mtime.as_secs(), mtime.subsec_nanos());
        // Ferric Oxide: an append ignores `offset`; the kernel moves the description's
        // cursor to the size `fsize` reports afterwards.
        let (effective_offset, count) = if self.flags & O_APPEND == O_APPEND {
            let start = tx.append_node(self.node_ptr, buf, secs, nsecs)?;
            (start, buf.len())
        } else {
            let count = tx.write_node(self.node_ptr, offset, buf, secs, nsecs)?;
            (offset, count)
        };
        // Ferric Oxide: live mappings see the write, so a range reused while mapped holds the
        // file's bytes when `fmap` marks it current.
        if let Some(fmap_info) = fmaps.get_mut(&self.node_ptr.id()) {
            fmap_info.write_through(effective_offset, &buf[..count.min(buf.len())]);
        }
        Ok(count)
    }

    fn fsize(&mut self, tx: &mut Transaction<D>) -> Result<u64> {
        let node = tx.read_tree(self.node_ptr)?;
        Ok(node.data().size())
    }

    fn fmap(
        &mut self,
        fmaps: &mut Fmaps,
        flags: MapFlags,
        unaligned_size: usize,
        offset: u64,
        tx: &mut Transaction<D>,
    ) -> Result<usize> {
        let accmode = self.flags & O_ACCMODE;
        if flags.contains(PROT_READ) && !(accmode == O_RDWR || accmode == O_RDONLY) {
            return Err(Error::new(EBADF));
        }
        if flags.contains(PROT_WRITE) && !(accmode == O_RDWR || accmode == O_WRONLY) {
            return Err(Error::new(EBADF));
        }

        // TODO: PROT_EXEC? It is however unenforcable without restricting anonymous mmap, since a
        // program can always map anonymous RW-, read from a file, then remap as R-E. But it might
        // be usable as a hint, prohibiting direct executable mmaps at least.

        // TODO: Pass entry directory to Resource trait functions, since the node_ptr can be
        // obtained by the caller.
        let fmap_info = fmaps
            .get_mut(&self.node_ptr.id())
            .ok_or(Error::new(EBADFD))?;

        let opening = !fmap_info.in_use();
        if opening {
            // Notify filesystem of open
            tx.on_open_node(self.node_ptr)?;
        }

        match fmap_info.map(self.node_ptr, flags, unaligned_size, offset, tx) {
            Ok(address) => Ok(address as usize),
            Err(err) => {
                if opening {
                    if let Err(close_err) = tx.on_close_node(self.node_ptr) {
                        log::error!(
                            "failed to close node {} after a failed fmap: {close_err}",
                            self.node_ptr.id()
                        );
                    }
                }
                Err(err)
            }
        }
    }

    fn funmap(
        &mut self,
        fmaps: &mut Fmaps,
        offset: u64,
        size: usize,
        writes_back: bool,
        tx: &mut Transaction<D>,
    ) -> Result<()> {
        let node_id = self.node_ptr.id();
        let fmap_info = fmaps.get_mut(&node_id).ok_or(Error::new(EBADFD))?;

        let Unmapped {
            dropped,
            written_back,
        } = fmap_info.unmap(self.node_ptr, offset, size, writes_back, tx)?;
        if let Err(err) = &written_back {
            log::error!("failed to write back fmap of node {node_id}: {err}");
        }

        // Ferric Oxide: a funmap that dropped no mapping must not close the node a second
        // time. Once nothing uses the file, its buffer goes (#373).
        if dropped && release_unused(fmaps, node_id) {
            // Notify filesystem of close
            tx.on_close_node(self.node_ptr)?;
        }

        written_back
    }

    fn fcntl(&mut self, cmd: usize, arg: usize) -> Result<usize> {
        match cmd {
            F_GETFL => Ok(self.flags),
            F_SETFL => {
                self.flags = (self.flags & O_ACCMODE) | (arg & !O_ACCMODE);
                Ok(0)
            }
            _ => Err(Error::new(EINVAL)),
        }
    }

    fn path(&self) -> &str {
        &self.path
    }

    fn sync(&mut self, fmaps: &mut Fmaps, tx: &mut Transaction<D>) -> Result<()> {
        if let Some(fmap_info) = fmaps.get(&self.node_ptr.id()) {
            fmap_info.sync(self.node_ptr, tx)?;
        }
        Ok(())
    }

    fn truncate(&mut self, len: u64, tx: &mut Transaction<D>) -> Result<()> {
        if self.flags & O_ACCMODE == O_RDWR || self.flags & O_ACCMODE == O_WRONLY {
            let mtime = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
            tx.truncate_node(self.node_ptr, len, mtime.as_secs(), mtime.subsec_nanos())?;
            Ok(())
        } else {
            Err(Error::new(EBADF))
        }
    }

    fn getdents<'buf>(
        &mut self,
        _buf: DirentBuf<&'buf mut [u8]>,
        _opaque_offset: u64,
        _tx: &mut Transaction<D>,
    ) -> Result<DirentBuf<&'buf mut [u8]>> {
        Err(Error::new(ENOTDIR))
    }
}
