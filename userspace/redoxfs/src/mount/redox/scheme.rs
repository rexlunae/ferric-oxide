use std::collections::{BTreeMap, BTreeSet};
use std::marker::PhantomData;
use std::mem;
use std::str;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use alloc::borrow::Cow;
use ferric_abi::new_fd::APPENDS;
use libredox::Fd;
use redox_path::RedoxReference;
use redox_path::RedoxScheme;
use redox_path::RedoxStr;
use redox_scheme::{scheme::SchemeSync, CallerCtx, OpenResult, SendFdRequest, Socket};
use smallvec::SmallVec;
use syscall::data::{Stat, StatVfs, StdFsCallMeta, TimeSpec};
use syscall::dirent::DirentBuf;
use syscall::error::{
    Error, Result, EACCES, EBADF, EBUSY, EEXIST, EINVAL, EIO, EISDIR, ELOOP, ENOENT, ENOTDIR,
    ENOTEMPTY, EOPNOTSUPP, EPERM, EXDEV,
};
use syscall::flag::{
    EventFlags, MapFlags, StdFsCallKind, F_GETFL, O_ACCMODE, O_APPEND, O_CREAT, O_DIRECTORY,
    O_EXCL, O_NOFOLLOW, O_RDONLY, O_RDWR, O_STAT, O_SYMLINK, O_TRUNC, O_WRONLY,
};
use syscall::schemev2::NewFdFlags;
use syscall::FobtainFdFlags;
use syscall::FsCall;
use syscall::MunmapFlags;

use redox_path::RedoxPath;

use crate::{Disk, FileSystem, Node, Transaction, TreeData, TreePtr, BLOCK_SIZE};

use super::resource::{DirResource, Entry, FileMmapInfo, FileResource, Resource};
use crate::fmap::release_unused;

enum Handle<D: Disk> {
    ResourceDir((DirResource, PhantomData<D>)),
    ResourceFile((FileResource, PhantomData<D>)),
    ResourceExternal((String, PhantomData<D>)),
    SchemeRoot,
}

enum ResolveResult<'a, T> {
    Normal(T),
    External(RedoxPath<'a>),
}

impl<'a, T> ResolveResult<'a, T>
where
    T: Sized,
{
    pub fn normal(self) -> Result<T> {
        match self {
            ResolveResult::Normal(t) => Ok(t),
            ResolveResult::External(_) => Err(Error::new(EXDEV)),
        }
    }
}

impl<D: Disk> Handle<D> {
    pub fn resource(&self) -> Result<&dyn Resource<D>> {
        match self {
            Handle::ResourceDir((dir_resource, _)) => Ok(dir_resource as &dyn Resource<D>),
            Handle::ResourceFile((file_resource, _)) => Ok(file_resource),
            Handle::ResourceExternal(_) => Err(Error::new(EXDEV)),
            Handle::SchemeRoot => Err(Error::new(EBADF)),
        }
    }
    pub fn resource_mut(&mut self) -> Result<&mut dyn Resource<D>> {
        match self {
            Handle::ResourceDir((dir_resource, _)) => Ok(dir_resource as &mut dyn Resource<D>),
            Handle::ResourceFile((file_resource, _)) => Ok(file_resource),
            Handle::ResourceExternal(_) => Err(Error::new(EXDEV)),
            Handle::SchemeRoot => Err(Error::new(EBADF)),
        }
    }
    pub fn get_resource(res: Option<&Self>) -> Result<&dyn Resource<D>> {
        res.ok_or(Error::new(EBADF)).and_then(|s| s.resource())
    }
    pub fn get_resource_mut(res: Option<&mut Self>) -> Result<&mut dyn Resource<D>> {
        res.ok_or(Error::new(EBADF)).and_then(|s| s.resource_mut())
    }
    pub fn get_resource_or(res: Option<&Self>) -> Result<Option<&dyn Resource<D>>> {
        res.ok_or(Error::new(EBADF)).map(|s| s.resource().ok())
    }
}

pub struct FileScheme<'sock, D: Disk> {
    scheme_name: RedoxScheme<'sock>,
    mounted_path: String,
    pub(crate) fs: FileSystem<D>,
    socket: &'sock Socket,
    next_id: AtomicUsize,
    handles: BTreeMap<usize, Handle<D>>,
    fmap: super::resource::Fmaps,

    // Map of file id to other scheme's file descriptor.
    other_scheme_fd_map: BTreeMap<u32, Fd>,

    // Open handle IDs whose underlying node has been unlinked (last link
    // removed) so `fpath` and relative `openat`/`unlinkat` report `ENOENT`
    // instead of reusing a stale pre-removal path.
    unlinked_handles: BTreeSet<usize>,

    proc_creds_capability: Fd,

    // Ferric Oxide: the kernel's page cache, when it has one (see `pcache`).
    pcache: Option<super::pcache::PageCache>,
}

impl<'sock, D: Disk> FileScheme<'sock, D> {
    /// Drop state for a node whose last link disappeared in a committed transaction.
    fn removed(&mut self, node_id: u32) {
        self.other_scheme_fd_map.remove(&node_id);
        if let Some(pcache) = &mut self.pcache {
            pcache.removed(node_id);
        }
        for (&handle_id, handle) in &self.handles {
            if handle
                .resource()
                .is_ok_and(|res| res.node_ptr().id() == node_id)
            {
                self.unlinked_handles.insert(handle_id);
            }
        }
    }

    /// Ferric Oxide: tells the page cache how many mapped ranges of `node_ptr` there are now,
    /// and how many of them RedoxFS writes back, after a mapping changed.
    fn mappings_changed(&mut self, node_ptr: TreePtr<Node>) {
        if let Some(pcache) = &mut self.pcache {
            let (mapped, writable) = self
                .fmap
                .get(&node_ptr.id())
                .map_or((0, 0), |info| (info.mappings(), info.writable_mappings()));
            pcache.mappings_changed(node_ptr, mapped, writable);
        }
    }

    /// Ferric Oxide: writes the page cache's dirty pages back, at unmount.
    pub fn flush_page_cache(&mut self) {
        if let Some(pcache) = &mut self.pcache {
            pcache.flush_all(&mut self.fs, &mut self.fmap);
        }
    }

    pub fn new(
        scheme_name: String,
        mounted_path: String,
        fs: FileSystem<D>,
        socket: &'sock Socket,
    ) -> Result<FileScheme<'sock, D>> {
        let pcache = super::pcache::PageCache::start(socket);
        Ok(FileScheme {
            scheme_name: RedoxScheme::new(scheme_name)
                .expect("scheme name for FileScheme is not valid"),
            mounted_path,
            fs,
            socket,
            next_id: AtomicUsize::new(1),
            handles: BTreeMap::new(),
            fmap: BTreeMap::new(),
            other_scheme_fd_map: BTreeMap::new(),
            unlinked_handles: BTreeSet::new(),
            proc_creds_capability: {
                libredox::Fd::open(
                    "/scheme/proc/proc-creds-capability",
                    libredox::flag::O_RDONLY,
                    0,
                )?
            },
            pcache,
        })
    }

    /// Resolve a symbolic link of given `node`. `full_path` must be non-canonicalized path from root node.
    fn resolve_symlink<'a>(
        scheme_name: &RedoxScheme<'sock>,
        tx: &mut Transaction<D>,
        uid: u32,
        gid: u32,
        full_path: RedoxReference<'a>,
        node: TreeData<Node>,
        nodes: &mut SmallVec<[(TreeData<Node>, String); 16]>,
    ) -> Result<ResolveResult<'a, RedoxReference<'a>>> {
        let atime = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
        // symbolic link is relative to this part of the url
        let mut working_dir = full_path.dirname();
        // node of the link
        let mut node = node;

        for _ in 0..64 {
            // XXX What should the limit be?
            assert!(node.data().is_symlink());
            let mut buf = [0; 4096];
            let count = tx.read_node(
                node.ptr(),
                0,
                &mut buf,
                atime.as_secs(),
                atime.subsec_nanos(),
            )?;

            let path = str::from_utf8(&buf[..count]).or(Err(Error::new(EINVAL)))?;
            let path = RedoxStr::new(path).ok_or(Error::new(EINVAL))?;
            let target_reference = match path {
                RedoxStr::Absolute(redox_path) => {
                    if redox_path
                        .get_scheme()
                        .is_some_and(|s| s.as_ref() != scheme_name.as_ref())
                    {
                        // The remaining path will get appended by `path_nodes`
                        return Ok(ResolveResult::External(redox_path.into_owned()));
                    }
                    redox_path.to_reference()
                }
                RedoxStr::Relative(redox_reference) => {
                    working_dir.join_checked(redox_reference).canonical()
                }
            };

            nodes.clear();
            match Self::path_nodes(
                scheme_name,
                tx,
                TreePtr::root(),
                &target_reference,
                uid,
                gid,
                nodes,
            )? {
                ResolveResult::Normal(Some((next_node, next_node_name))) => {
                    if !next_node.data().is_symlink() {
                        nodes.push((next_node, next_node_name));
                        return Ok(ResolveResult::Normal(target_reference.into_owned()));
                    }
                    node = next_node;
                    working_dir = target_reference.dirname()
                }
                ResolveResult::Normal(None) => return Err(Error::new(ENOENT)),
                // Should have appended the remaining path
                ResolveResult::External(redox_path) => {
                    return Ok(ResolveResult::External(redox_path.into_owned()));
                }
            }
        }
        Err(Error::new(ELOOP))
    }

    fn handle_connect(&mut self, id: usize, payload: &mut [u8]) -> Result<usize> {
        let resource = Handle::get_resource(self.handles.get(&id))?;
        let inode_id = resource.node_ptr().id();
        let target_fd = self
            .other_scheme_fd_map
            .get(&inode_id)
            .ok_or(Error::new(EBADF))?;
        let len = libredox::call::get_socket_token(target_fd.raw(), payload)?;
        return Ok(len);
    }

    fn open(
        &mut self,
        url: RedoxReference<'_>,
        flags: usize,
        ctx: &CallerCtx,
    ) -> Result<OpenResult> {
        self.open_internal(TreePtr::root(), url, flags, ctx)
    }

    fn open_internal(
        &mut self,
        start_ptr: TreePtr<Node>,
        path: RedoxReference<'_>,
        flags: usize,
        ctx: &CallerCtx,
    ) -> Result<OpenResult> {
        self.open_internal_with_meta(start_ptr, path, None, None, flags, ctx)
    }

    fn open_internal_with_meta(
        &mut self,
        start_ptr: TreePtr<Node>,
        path: RedoxReference<'_>,
        override_path: Option<&str>,
        override_parent: Option<TreePtr<Node>>,
        flags: usize,
        ctx: &CallerCtx,
    ) -> Result<OpenResult> {
        let CallerCtx { uid, gid, .. } = *ctx;

        // println!("Open '{}' {:X}", &path, flags);

        //TODO: try to move things into one transaction
        let scheme_name = &self.scheme_name;
        let mut nodes = SmallVec::new();
        let node_opt = self
            .fs
            .tx(|tx| Self::path_nodes(scheme_name, tx, start_ptr, &path, uid, gid, &mut nodes))?;
        let parent_ptr_opt = override_parent.or_else(|| nodes.last().map(|x| x.0.ptr()));
        let display_path = override_path.unwrap_or_else(|| path.as_ref());
        let handle: Handle<D> = match node_opt {
            ResolveResult::External(path) => return self.open_external(path, flags),
            ResolveResult::Normal(Some((node, _node_name))) => {
                if flags & (O_CREAT | O_EXCL) == O_CREAT | O_EXCL {
                    return Err(Error::new(EEXIST));
                } else if node.data().is_dir() {
                    if flags & O_ACCMODE == O_RDONLY {
                        if !node.data().permission(uid, gid, Node::MODE_READ) {
                            // println!("dir not readable {:o}", node.data().mode);
                            return Err(Error::new(EACCES));
                        }

                        let mut children = Vec::new();
                        self.fs.tx(|tx| tx.child_nodes(node.ptr(), &mut children))?;

                        let mut data = Vec::new();
                        for child in children.iter() {
                            if let Some(child_name) = child.name() {
                                data.push(Entry {
                                    node_ptr: child.node_ptr(),
                                    name: child_name.to_string(),
                                });
                            }
                        }

                        Handle::ResourceDir((
                            DirResource::new(
                                display_path.to_string(),
                                parent_ptr_opt,
                                node.ptr(),
                                Some(data),
                                uid,
                            ),
                            PhantomData,
                        ))
                    } else if flags & O_WRONLY == O_WRONLY {
                        // println!("{:X} & {:X}: EISDIR {}", flags, O_DIRECTORY, path);
                        return Err(Error::new(EISDIR));
                    } else {
                        Handle::ResourceDir((
                            DirResource::new(
                                display_path.to_string(),
                                parent_ptr_opt,
                                node.ptr(),
                                None,
                                uid,
                            ),
                            PhantomData,
                        ))
                    }
                } else if node.data().is_symlink()
                    && !(flags & O_NOFOLLOW == O_NOFOLLOW)
                    // TODO: Old relibc symlink traversal, delete this condition later
                    && !(flags & O_SYMLINK == O_SYMLINK && flags & O_RDONLY == O_RDONLY)
                {
                    // Without O_NOFOLLOW, we have to continue traversing symlink
                    let mut resolve_nodes = SmallVec::new();
                    let resolved = self.fs.tx(|tx| {
                        Self::resolve_symlink(
                            scheme_name,
                            tx,
                            uid,
                            gid,
                            path,
                            node,
                            &mut resolve_nodes,
                        )
                    })?;
                    return match resolved {
                        ResolveResult::Normal(redox_reference) => {
                            self.open(redox_reference, flags, ctx)
                        }
                        ResolveResult::External(redox_path) => {
                            self.open_external(redox_path, flags)
                        }
                    };
                } else if node.data().is_symlink()
                    && flags & O_NOFOLLOW == O_NOFOLLOW
                    && flags & O_STAT != O_STAT
                {
                    return Err(Error::new(ELOOP));
                } else if !node.data().is_symlink() && flags & O_SYMLINK == O_SYMLINK {
                    return Err(Error::new(EINVAL));
                } else {
                    let node_ptr = node.ptr();

                    if flags & O_DIRECTORY == O_DIRECTORY {
                        // println!("{:X} & {:X}: ENOTDIR {}", flags, O_DIRECTORY, path);
                        return Err(Error::new(ENOTDIR));
                    }

                    if (flags & O_ACCMODE == O_RDONLY || flags & O_ACCMODE == O_RDWR)
                        && !node.data().permission(uid, gid, Node::MODE_READ)
                    {
                        // println!("file not readable {:o}", node.data().mode);
                        return Err(Error::new(EACCES));
                    }

                    if (flags & O_ACCMODE == O_WRONLY || flags & O_ACCMODE == O_RDWR)
                        && !node.data().permission(uid, gid, Node::MODE_WRITE)
                    {
                        // println!("file not writable {:o}", node.data().mode);
                        return Err(Error::new(EACCES));
                    }

                    if flags & O_TRUNC == O_TRUNC {
                        if !node.data().permission(uid, gid, Node::MODE_WRITE) {
                            // println!("file not writable {:o}", node.data().mode);
                            return Err(Error::new(EACCES));
                        }

                        // Ferric Oxide: write another description's cached writes back and
                        // hold them first, so the truncation never drops acknowledged writes.
                        let mut pcache = self.pcache.as_mut();
                        let before = match pcache.as_deref_mut() {
                            Some(c) => c.begin_change(&mut self.fs, &mut self.fmap, node_ptr)?,
                            None => None,
                        };
                        let mtime = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
                        let truncated = self.fs.tx(|tx| {
                            tx.truncate_node(node_ptr, 0, mtime.as_secs(), mtime.subsec_nanos())
                        });
                        // Also on failure, which releases the hold.
                        if let (Some(pcache), Some(before)) = (pcache, before) {
                            pcache.changed(&mut self.fs, node_ptr, before, 0, 0);
                        }
                        truncated?;
                    }

                    Handle::ResourceFile((
                        FileResource::new(
                            display_path.to_string(),
                            parent_ptr_opt,
                            node_ptr,
                            flags,
                            uid,
                        ),
                        PhantomData,
                    ))
                }
            }
            ResolveResult::Normal(None) => {
                if flags & O_CREAT != O_CREAT {
                    return Err(Error::new(ENOENT));
                }
                let mut last_part = String::new();
                for part in path.as_ref().split('/') {
                    if !part.is_empty() {
                        last_part = part.to_string();
                    }
                }
                if last_part.is_empty() {
                    return Err(Error::new(EPERM));
                }
                let Some((parent, _parent_name)) = nodes.last() else {
                    return Err(Error::new(EPERM));
                };
                if !parent.data().permission(uid, gid, Node::MODE_WRITE) {
                    // println!("dir not writable {:o}", parent.1.mode);
                    return Err(Error::new(EACCES));
                }

                let dir = flags & O_DIRECTORY == O_DIRECTORY;
                let mode_type = if dir {
                    Node::MODE_DIR
                } else if flags & O_SYMLINK == O_SYMLINK {
                    Node::MODE_SYMLINK
                } else if (flags as u16 & Node::MODE_TYPE) == Node::MODE_SOCK {
                    Node::MODE_SOCK
                } else {
                    Node::MODE_FILE
                };

                let node_ptr = self.fs.tx(|tx| {
                    let ctime = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
                    let mut node = tx.create_node(
                        parent.ptr(),
                        &last_part,
                        mode_type as u16 | (flags as u16 & Node::MODE_PERM),
                        ctime.as_secs(),
                        ctime.subsec_nanos(),
                    )?;
                    let node_ptr = node.ptr();
                    if node.data().uid() != uid || node.data().gid() != gid {
                        node.data_mut().set_uid(uid);
                        node.data_mut().set_gid(gid);
                        tx.sync_tree(node)?;
                    }
                    Ok(node_ptr)
                })?;

                if dir {
                    Handle::ResourceDir((
                        DirResource::new(path.to_string(), parent_ptr_opt, node_ptr, None, uid),
                        PhantomData,
                    ))
                } else {
                    Handle::ResourceFile((
                        FileResource::new(
                            display_path.to_string(),
                            parent_ptr_opt,
                            node_ptr,
                            flags,
                            uid,
                        ),
                        PhantomData,
                    ))
                }
            }
        };

        let node_ptr = handle.resource().unwrap().node_ptr();
        {
            let fmap_info = self
                .fmap
                .entry(node_ptr.id())
                .or_insert_with(FileMmapInfo::new);
            if !fmap_info.in_use() {
                // Ferric Oxide: see `FileMmapInfo::invalidate`.
                fmap_info.invalidate();
                // Notify filesystem of open
                self.fs.tx(|tx| tx.on_open_node(node_ptr))?;
            }
            fmap_info.open_fds += 1;
        }

        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        self.handles.insert(id, handle);

        // Ferric Oxide: the kernel serves reads of files opened read-only from its page cache,
        // and with cached writes, reads and writes of the others too (`pcache`).
        if let Some(pcache) = &mut self.pcache {
            if flags & (O_STAT | O_SYMLINK) == 0 {
                pcache.attach(&mut self.fs, id, node_ptr, flags);
            }
        }

        // Ferric Oxide: `O_APPEND` writes go to the end (`FileResource::write`), so the kernel
        // may move the cursor to `fsize` after them (#244).
        Ok(OpenResult::ThisScheme {
            number: id,
            flags: NewFdFlags::POSITIONED | NewFdFlags::from_bits_retain(APPENDS),
        })
    }

    fn open_external(&mut self, redox_path: RedoxPath<'_>, flags: usize) -> Result<OpenResult> {
        if flags & syscall::O_SYMLINK == 0 || flags & syscall::O_CREAT != 0 {
            // Handle::ResourceExternal is relibc internal behavior which relibc should resolve
            // into by open() from the path of this `fpath` before returning the handle to user
            return Err(Error::new(EXDEV));
        }
        let path = redox_path.to_standard().to_string();
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let handle = Handle::ResourceExternal((path, PhantomData));
        self.handles.insert(id, handle);
        Ok(OpenResult::ThisScheme {
            number: id,
            flags: NewFdFlags::POSITIONED,
        })
    }

    fn unlink_internal(
        &mut self,
        start_ptr: TreePtr<Node>,
        path: &RedoxReference<'_>,
        flags: usize,
        uid: u32,
        gid: u32,
    ) -> Result<()> {
        let scheme_name = &self.scheme_name;

        let unlink_result = self.fs.tx(|tx| {
            let mut nodes = SmallVec::new();

            let Some((child, child_name)) =
                Self::path_nodes(scheme_name, tx, start_ptr, path, uid, gid, &mut nodes)?
                    .normal()?
            else {
                return Err(Error::new(ENOENT));
            };

            let Some((parent, _parent_name)) = nodes.last() else {
                return Err(Error::new(EPERM));
            };

            if !parent.data().permission(uid, gid, Node::MODE_WRITE) {
                // println!("dir not writable {:o}", parent.1.mode);
                return Err(Error::new(EACCES));
            }

            // Check AT_REMOVEDIR
            if flags & syscall::AT_REMOVEDIR == syscall::AT_REMOVEDIR {
                // --- rmdir ---
                if child.data().is_dir() {
                    if !child.data().permission(uid, gid, Node::MODE_WRITE) {
                        return Err(Error::new(EACCES));
                    }
                    tx.remove_node(parent.ptr(), &child_name, Node::MODE_DIR)
                } else {
                    Err(Error::new(ENOTDIR))
                }
            } else {
                // --- unlink ---
                if !child.data().is_dir() {
                    if child.data().uid() != uid && uid != 0 {
                        // println!("file not owned by current user {}", parent.1.uid);
                        return Err(Error::new(EACCES));
                    }

                    let mode = if child.data().is_symlink() {
                        Node::MODE_SYMLINK
                    } else if child.data().is_sock() {
                        Node::MODE_SOCK
                    } else {
                        Node::MODE_FILE
                    };

                    tx.remove_node(parent.ptr(), &child_name, mode)
                } else {
                    Err(Error::new(EISDIR))
                }
            }
        });

        let Some(node_id) = unlink_result? else {
            return Ok(());
        };

        self.removed(node_id);

        Ok(())
    }

    fn path_nodes<'a>(
        scheme_name: &RedoxScheme<'sock>,
        tx: &mut Transaction<D>,
        start_ptr: TreePtr<Node>,
        path: &'a RedoxReference<'a>,
        uid: u32,
        gid: u32,
        nodes: &mut SmallVec<[(TreeData<Node>, String); 16]>,
    ) -> Result<ResolveResult<'a, Option<(TreeData<Node>, String)>>> {
        let mut parts = path
            .as_ref()
            .split('/')
            .filter(|part| !part.is_empty() && *part != ".")
            .peekable();
        let mut part_opt: Option<&str> = None;
        let mut node_ptr = start_ptr;
        let mut node_name = String::new();
        loop {
            let node_res = match part_opt {
                None => tx.read_tree(node_ptr),
                Some(part) => {
                    node_name = part.to_string();
                    tx.find_node(node_ptr, part)
                }
            };

            part_opt = parts.next();
            if let Some(part) = part_opt {
                let node = node_res?;
                if !node.data().permission(uid, gid, Node::MODE_EXEC) {
                    return Err(Error::new(EACCES));
                }
                if node.data().is_symlink() {
                    let mut url = String::new();
                    for (_parent, parent_name) in nodes.iter() {
                        if !url.is_empty() {
                            url.push('/');
                        }
                        url.push_str(&parent_name);
                    }
                    let url = RedoxReference::new(url).ok_or(Error::new(EINVAL))?;
                    if let ResolveResult::External(mut path) =
                        Self::resolve_symlink(scheme_name, tx, uid, gid, url, node, nodes)?
                    {
                        path = path.join(part).ok_or(Error::new(EINVAL))?;
                        while let Some(part) = parts.next() {
                            path = path.join(part).ok_or(Error::new(EINVAL))?;
                        }
                        return Ok(ResolveResult::External(path));
                    }
                    node_ptr = nodes.last().unwrap().0.ptr();
                } else if !node.data().is_dir() {
                    return Err(Error::new(ENOTDIR));
                } else {
                    node_ptr = node.ptr();
                    nodes.push((node, part.to_string()));
                }
            } else {
                return Ok(ResolveResult::Normal(match node_res {
                    Ok(node) => Some((node, node_name)),
                    Err(err) => match err.errno {
                        ENOENT => None,
                        _ => return Err(err),
                    },
                }));
            }
        }
    }

    /// returns (orig_parent_ptr, orig_node, new_parent, new_name)
    fn validate_new_link<'a>(
        scheme_name: &'_ RedoxScheme<'sock>,
        file: &'_ dyn Resource<D>,
        new_path: &'a RedoxReference<'a>,
        ctx: &'_ CallerCtx,
        tx: &mut Transaction<'_, D>,
    ) -> Result<
        (
            TreePtr<Node>,
            TreeData<Node>,
            TreeData<Node>,
            RedoxReference<'a>,
        ),
        Error,
    > {
        //TODO: Check for EINVAL
        // The new pathname contained a path prefix of the old, or, more generally,
        // an attempt was made to make a directory a subdirectory of itself.

        let uid = ctx.uid;
        let gid = ctx.gid;

        let (new_path_parent, Some(new_name)) = new_path.dirname_split() else {
            return Err(Error::new(EPERM));
        };

        let new_path = match RedoxStr::from(new_path_parent)
            .as_abs()
            .and_then(|s| s.as_parts())
        {
            Some((s, _)) if &s != scheme_name => return Err(Error::new(EXDEV)),
            Some((_, r)) => r.join_checked(new_name.clone()),
            None => new_path.clone(),
        };

        let orig_parent_ptr = match file.parent_ptr_opt() {
            Some(some) => some,
            None => {
                // println!("orig is root");
                return Err(Error::new(EBUSY));
            }
        };
        let orig_node = tx.read_tree(file.node_ptr())?;
        if !orig_node.data().owner(uid) {
            // println!("orig_node not owned by caller {}", uid);
            return Err(Error::new(EACCES));
        }
        let mut new_nodes = SmallVec::new();
        let new_node_opt = Self::path_nodes(
            scheme_name,
            tx,
            TreePtr::root(),
            &new_path,
            uid,
            gid,
            &mut new_nodes,
        )?
        .normal()?;

        let Some((new_parent, _)) = new_nodes.pop() else {
            return Err(Error::new(EPERM));
        };
        if !new_parent.data().owner(uid) {
            // println!("new_parent not owned by caller {}", uid);
            return Err(Error::new(EACCES));
        }
        if let Some((ref new_node, _)) = new_node_opt {
            if !new_node.data().owner(uid) {
                // println!("new dir not owned by caller {}", uid);
                return Err(Error::new(EACCES));
            }

            if new_node.data().is_dir() {
                if !orig_node.data().is_dir() {
                    // println!("orig_node is file, new is dir");
                    return Err(Error::new(EACCES));
                }

                let mut children = Vec::new();
                tx.child_nodes(new_node.ptr(), &mut children)?;

                if !children.is_empty() {
                    // println!("new dir not empty");
                    return Err(Error::new(ENOTEMPTY));
                }
            } else {
                if orig_node.data().is_dir() {
                    // println!("orig_node is dir, new is file");
                    return Err(Error::new(ENOTDIR));
                }
            }
        }
        Ok((orig_parent_ptr, orig_node, new_parent, new_name))
    }
}

/// Join two paths and canonicalize it
pub fn resolve_path<'a, 'b, D: Disk>(
    dir: &'a dyn Resource<D>,
    path: RedoxReference<'b>,
) -> Result<RedoxReference<'b>> {
    Ok(dir.redox_path().join_checked(path).canonical())
}

impl<'sock, D: Disk> SchemeSync for FileScheme<'sock, D> {
    fn scheme_root(&mut self) -> Result<usize> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        self.handles.insert(id, Handle::SchemeRoot);
        Ok(id)
    }

    fn openat(
        &mut self,
        dirfd: usize,
        path: &str,
        flags: usize,
        _fcntl_flags: u32,
        ctx: &CallerCtx,
    ) -> Result<OpenResult> {
        // Reopening an existing handle by empty relative path (used by Linux
        // `/proc/self/fd/<n>`): open its exact inode directly so file identity
        // is preserved even if the original pathname was unlinked or replaced.
        if path.is_empty() {
            if let Some(res) = Handle::get_resource_or(self.handles.get(&dirfd))? {
                let node_ptr = res.node_ptr();
                let orig_path = res.path().to_string();
                let orig_parent = res.parent_ptr_opt();
                let was_unlinked = self.unlinked_handles.contains(&dirfd);
                let empty_ref = RedoxReference::new("").ok_or(Error::new(EINVAL))?;
                let result = self.open_internal_with_meta(
                    node_ptr,
                    empty_ref,
                    Some(&orig_path),
                    orig_parent,
                    flags,
                    ctx,
                )?;
                if was_unlinked {
                    if let OpenResult::ThisScheme { number, .. } = result {
                        self.unlinked_handles.insert(number);
                    }
                }
                return Ok(result);
            }
        }
        let path = RedoxReference::new(path).ok_or(Error::new(EINVAL))?;
        if path.is_relative() && self.unlinked_handles.contains(&dirfd) {
            return Err(Error::new(ENOENT));
        }
        let path_to_open = match Handle::get_resource_or(self.handles.get(&dirfd))? {
            // If pathname is absolute, then dirfd is ignored.
            Some(res) if path.is_relative() => resolve_path(res, path)?,
            _ => path.canonical(),
        };
        self.open_internal(TreePtr::root(), path_to_open.to_relative(), flags, ctx)
    }

    fn unlinkat(&mut self, dirfd: usize, path: &str, flags: usize, ctx: &CallerCtx) -> Result<()> {
        let uid = ctx.uid;
        let gid = ctx.gid;
        let path = RedoxReference::new(path).ok_or(Error::new(EINVAL))?;
        if path.is_relative() && self.unlinked_handles.contains(&dirfd) {
            return Err(Error::new(ENOENT));
        }
        let path = match Handle::get_resource_or(self.handles.get(&dirfd))? {
            // If pathname is absolute, then dirfd is ignored.
            Some(res) if path.is_relative() => resolve_path(res, path)?,
            _ => path.canonical(),
        };
        let start_ptr = TreePtr::root();

        // println!("Unlinkat '{}' flags: {:X}", path, flags);

        self.unlink_internal(start_ptr, &path, flags, uid, gid)
    }

    /* Resource operations */
    fn read(
        &mut self,
        id: usize,
        buf: &mut [u8],
        offset: u64,
        _fcntl_flags: u32,
        _ctx: &CallerCtx,
    ) -> Result<usize> {
        // println!("Read {}, {:X} {}", id, buf.as_ptr() as usize, buf.len());
        let file = Handle::get_resource_mut(self.handles.get_mut(&id))?;
        // Ferric Oxide: the page cache's dirty pages of the file go back first.
        if let Some(pcache) = &mut self.pcache {
            pcache.before_read(&mut self.fs, &mut self.fmap, file.node_ptr())?;
        }
        self.fs.tx(|tx| file.read(&mut self.fmap, buf, offset, tx))
    }

    fn write(
        &mut self,
        id: usize,
        buf: &[u8],
        offset: u64,
        _fcntl_flags: u32,
        _ctx: &CallerCtx,
    ) -> Result<usize> {
        // println!("Write {}, {:X} {}", id, buf.as_ptr() as usize, buf.len());
        let file = Handle::get_resource_mut(self.handles.get_mut(&id))?;
        // Ferric Oxide: drop the pages the write changes from the page cache before replying,
        // after writing its dirty pages back and holding its cached writes.
        let node_ptr = file.node_ptr();
        let mut pcache = self.pcache.as_mut();
        let before = match pcache.as_deref_mut() {
            Some(c) => c.begin_change(&mut self.fs, &mut self.fmap, node_ptr)?,
            None => None,
        };
        let written = self.fs.tx(|tx| file.write(&mut self.fmap, buf, offset, tx));
        if let (Some(pcache), Some(before)) = (pcache, before) {
            // An append writes at the old end, whatever offset it was given.
            let start = if file.fcntl(F_GETFL, 0).is_ok_and(|fl| fl & O_APPEND != 0) {
                before
            } else {
                offset
            };
            // A failed write may still have changed some of the bytes.
            let len = written.as_ref().map_or(buf.len(), |&n| n);
            let end = start.saturating_add(len as u64);
            pcache.changed(&mut self.fs, node_ptr, before, start, end);
        }
        written
    }

    fn fsize(&mut self, id: usize, _ctx: &CallerCtx) -> Result<u64> {
        // println!("Seek {}, {} {}", id, pos, whence);
        let file = Handle::get_resource_mut(self.handles.get_mut(&id))?;
        self.fs.tx(|tx| file.fsize(tx))
    }

    fn fchmod(&mut self, id: usize, mode: u16, _ctx: &CallerCtx) -> Result<()> {
        let file = Handle::get_resource_mut(self.handles.get_mut(&id))?;
        self.fs.tx(|tx| file.fchmod(mode, tx))
    }

    fn fchown(&mut self, id: usize, new_uid: u32, new_gid: u32, _ctx: &CallerCtx) -> Result<()> {
        let file = Handle::get_resource_mut(self.handles.get_mut(&id))?;
        self.fs.tx(|tx| file.fchown(new_uid, new_gid, tx))
    }

    fn fcntl(&mut self, id: usize, cmd: usize, arg: usize, _ctx: &CallerCtx) -> Result<usize> {
        let file = Handle::get_resource_mut(self.handles.get_mut(&id))?;
        file.fcntl(cmd, arg)
    }

    fn fevent(&mut self, id: usize, _flags: EventFlags, _ctx: &CallerCtx) -> Result<EventFlags> {
        let _file = Handle::get_resource(self.handles.get(&id))?;
        // EPERM is returned for handles that are always readable or writable
        Err(Error::new(EPERM))
    }

    fn fpath(&mut self, id: usize, buf: &mut [u8], _ctx: &CallerCtx) -> Result<usize> {
        use std::io::Write;
        // println!("Fpath {}, {:X} {}", id, buf.as_ptr() as usize, buf.len());

        if self.unlinked_handles.contains(&id) {
            return Err(Error::new(ENOENT));
        }

        let mut writer = &mut buf[..];

        let handle = self.handles.get(&id);
        let path: Cow<'_, str> = match Handle::get_resource(handle.clone()) {
            Ok(file) => file.path().into(),
            Err(Error { errno: EXDEV }) => {
                let Some(Handle::ResourceExternal((path, _))) = handle else {
                    unreachable!()
                };
                return Ok(writer.write(path.as_bytes()).map_err(|_| Error::new(EIO))?);
            }
            Err(e) => return Err(e),
        };

        let path = path.as_bytes();
        let mut len = writer
            .write(self.mounted_path.as_bytes())
            .map_err(|_| Error::new(EIO))?;

        if !path.is_empty() {
            len += writer.write(b"/").map_err(|_| Error::new(EIO))?;
            len += writer.write(path).map_err(|_| Error::new(EIO))?;
        }

        Ok(len)
    }

    fn flink(&mut self, id: usize, url: &str, ctx: &CallerCtx) -> Result<usize> {
        let new_path = RedoxReference::new(url)
            .ok_or(Error::new(EINVAL))?
            .canonical();

        // println!("Flink {}, {} from {}, {}", id, new_path, ctx.uid, ctx.gid);

        let file = Handle::get_resource_mut(self.handles.get_mut(&id))?;

        let scheme_name = &self.scheme_name;
        self.fs.tx(|tx| {
            let (_, orig_node, new_parent, new_name) =
                Self::validate_new_link(scheme_name, file, &new_path, ctx, tx)?;

            tx.link_node(new_parent.ptr(), new_name.as_ref(), orig_node.ptr())?;

            file.set_path(new_path.as_ref());
            Ok(0)
        })
    }

    fn frename(&mut self, id: usize, url: &str, ctx: &CallerCtx) -> Result<usize> {
        let new_path = RedoxReference::new(url)
            .ok_or(Error::new(EINVAL))?
            .canonical();

        if self.unlinked_handles.contains(&id) {
            return Err(Error::new(ENOENT));
        }

        // println!("Frename {}, {} from {}, {}", id, new_path, ctx.uid, ctx.gid);

        let (old_path_owned, moved_node_id, new_path_owned, replaced) = {
            let file = Handle::get_resource_mut(self.handles.get_mut(&id))?;

            let old_path = file.redox_path();
            let (_, Some(old_name)) = old_path.dirname_split() else {
                return Err(Error::new(EPERM));
            };

            let scheme_name = &self.scheme_name;
            let old_name = old_name.as_ref();
            let old_path_owned = file.path().to_string();
            let moved_node_id = file.node_ptr().id();
            let replaced = self.fs.tx(|tx| {
                let (orig_parent_ptr, orig_node, new_parent, new_name) =
                    Self::validate_new_link(scheme_name, file, &new_path, ctx, tx)?;

                // Verify the cached directory entry still points to this handle's
                // inode so a stale or reopened handle cannot rename an unrelated
                // replacement file created at the old pathname.
                let current_entry = tx.find_node(orig_parent_ptr, old_name)?;
                if current_entry.ptr().id() != orig_node.ptr().id() {
                    return Err(Error::new(ENOENT));
                }

                tx.rename_node_replaced(
                    orig_parent_ptr,
                    old_name,
                    new_parent.ptr(),
                    new_name.as_ref(),
                )
            })?;

            (
                old_path_owned,
                moved_node_id,
                new_path.as_ref().to_string(),
                replaced,
            )
        };

        // Update cached paths on ALL open handles pointing to the renamed node
        // or its descendants (such as an open `cwd_fd` or `dirfd`) so `fpath`
        // and relative operations immediately reflect the new location.
        let old_prefix = if old_path_owned.is_empty() {
            None
        } else {
            Some(format!("{old_path_owned}/"))
        };
        for handle in self.handles.values_mut() {
            let Ok(res) = handle.resource_mut() else {
                continue;
            };
            if res.node_ptr().id() == moved_node_id {
                res.set_path(&new_path_owned);
            } else if let Some(ref prefix) = old_prefix {
                if let Some(suffix) = res.path().strip_prefix(prefix.as_str()) {
                    let updated = if new_path_owned.is_empty() {
                        suffix.to_string()
                    } else {
                        format!("{new_path_owned}/{suffix}")
                    };
                    res.set_path(&updated);
                }
            }
        }
        if let Some(node_id) = replaced {
            self.removed(node_id);
        }
        Ok(0)
    }

    fn fstat(&mut self, id: usize, stat: &mut Stat, _ctx: &CallerCtx) -> Result<()> {
        // println!("Fstat {}, {:X}", id, stat as *mut Stat as usize);
        let file = Handle::get_resource(self.handles.get(&id))?;
        self.fs.tx(|tx| file.stat(stat, tx))
    }

    fn fstatvfs(&mut self, id: usize, stat: &mut StatVfs, _ctx: &CallerCtx) -> Result<()> {
        let _file = Handle::get_resource(self.handles.get(&id))?;
        stat.f_bsize = BLOCK_SIZE as u32;
        stat.f_blocks = self.fs.header.size() / (stat.f_bsize as u64);
        stat.f_bfree = self.fs.allocator().free();
        stat.f_bavail = stat.f_bfree;

        Ok(())
    }

    fn fsync(&mut self, id: usize, _ctx: &CallerCtx) -> Result<()> {
        // println!("Fsync {}", id);
        let file = Handle::get_resource_mut(self.handles.get_mut(&id))?;
        // Ferric Oxide: the page cache's dirty pages of the file go back first.
        if let Some(pcache) = &mut self.pcache {
            pcache.fsync(&mut self.fs, &mut self.fmap, file.node_ptr())?;
        }
        let fmaps = &mut self.fmap;

        self.fs.tx(|tx| file.sync(fmaps, tx))
    }

    fn ftruncate(&mut self, id: usize, len: u64, _ctx: &CallerCtx) -> Result<()> {
        // println!("Ftruncate {}, {}", id, len);
        let file = Handle::get_resource_mut(self.handles.get_mut(&id))?;
        let node_ptr = file.node_ptr();
        let mut pcache = self.pcache.as_mut();
        let before = match pcache.as_deref_mut() {
            Some(c) => c.begin_change(&mut self.fs, &mut self.fmap, node_ptr)?,
            None => None,
        };
        let truncated = self.fs.tx(|tx| file.truncate(len, tx));
        // Ferric Oxide: drop the pages between the old and the new end from the page cache.
        if let (Some(pcache), Some(before)) = (pcache, before) {
            pcache.changed(&mut self.fs, node_ptr, before, len, len);
        }
        truncated
    }

    fn futimens(&mut self, id: usize, times: &[TimeSpec], ctx: &CallerCtx) -> Result<()> {
        // println!("Futimens {}, {}", id, times.len());
        let file = Handle::get_resource_mut(self.handles.get_mut(&id))?;
        let caller = ferric_abi::id::Caller {
            uid: ctx.uid,
            gid: ctx.gid,
        };
        self.fs.tx(|tx| file.utimens(times, caller, tx))
    }

    fn getdents<'buf>(
        &mut self,
        id: usize,
        buf: DirentBuf<&'buf mut [u8]>,
        opaque_offset: u64,
    ) -> Result<DirentBuf<&'buf mut [u8]>> {
        let file = Handle::get_resource_mut(self.handles.get_mut(&id))?;
        self.fs.tx(|tx| file.getdents(buf, opaque_offset, tx))
    }

    fn mmap_prep(
        &mut self,
        id: usize,
        offset: u64,
        size: usize,
        flags: MapFlags,
        _ctx: &CallerCtx,
    ) -> Result<usize> {
        let file = Handle::get_resource_mut(self.handles.get_mut(&id))?;
        let node_ptr = file.node_ptr();
        // Ferric Oxide: the mapping shows the newest bytes, and the page cache holds the
        // file's cached writes until `mappings_changed` sees whether it is still mapped.
        if let Some(pcache) = &mut self.pcache {
            pcache.before_map(&mut self.fs, &mut self.fmap, node_ptr)?;
        }
        let fmaps = &mut self.fmap;

        let mapped = self.fs.tx(|tx| file.fmap(fmaps, flags, size, offset, tx));
        // Ferric Oxide: a shared writable mapping ends the file's page caching while it lasts.
        self.mappings_changed(node_ptr);
        mapped
    }
    fn munmap(
        &mut self,
        id: usize,
        offset: u64,
        size: usize,
        flags: MunmapFlags,
        _ctx: &CallerCtx,
    ) -> Result<()> {
        let file = Handle::get_resource_mut(self.handles.get_mut(&id))?;
        let fmaps = &mut self.fmap;

        let node_ptr = file.node_ptr();
        // Ferric Oxide: the kernel sets NEEDS_SYNC for a shared writable mapping.
        let writes_back = flags.contains(MunmapFlags::NEEDS_SYNC);
        let unmapped = self
            .fs
            .tx(|tx| file.funmap(fmaps, offset, size, writes_back, tx));
        // Ferric Oxide: the file may be cached again once its last shared writable mapping goes.
        self.mappings_changed(node_ptr);
        unmapped
    }

    fn on_close(&mut self, id: usize) {
        // println!("Close {}", id);
        self.unlinked_handles.remove(&id);
        let Some(file) = self.handles.remove(&id) else {
            return;
        };
        if let Some(pcache) = &mut self.pcache {
            pcache.closed(&mut self.fs, &mut self.fmap, id);
        }
        let Ok(resource) = file.resource() else {
            return;
        };
        let node_ptr = resource.node_ptr();
        let Some(file_info) = self.fmap.get_mut(&node_ptr.id()) else {
            return;
        };

        file_info.open_fds = file_info
            .open_fds
            .checked_sub(1)
            .expect("open_fds not tracked correctly");

        // Ferric Oxide: once no description or mapping uses the node, its entry goes, and with
        // it the mapping buffer (#373). Removing it used to leak, as dropping the entry never
        // unmapped the buffer; `FileMmapInfo` now returns it on drop.
        if release_unused(&mut self.fmap, node_ptr.id()) {
            // Notify filesystem of close
            if let Err(err) = self.fs.tx(|tx| tx.on_close_node(node_ptr)) {
                log::error!("failed to close node {}: {}", node_ptr.id(), err);
            }
        }
    }

    fn on_sendfd(&mut self, sendfd_request: &SendFdRequest) -> Result<usize> {
        let ctx = sendfd_request.caller();
        let uid = ctx.uid;
        let gid = ctx.gid;

        let parent_resource = Handle::get_resource(self.handles.get(&sendfd_request.id()))?;

        let mut new_fd = usize::MAX;
        if let Err(e) = sendfd_request.obtain_fd(
            &self.socket,
            FobtainFdFlags::empty(),
            std::slice::from_mut(&mut new_fd),
        ) {
            return Err(e);
        }
        let other_scheme_fd = Fd::new(new_fd);

        let parent_resource_ptr = parent_resource.node_ptr();

        let parent_node = self.fs.tx(|tx| tx.read_tree(parent_resource_ptr))?;
        if !parent_node.data().is_dir() {
            return Err(Error::new(ENOTDIR));
        }
        if !parent_node.data().permission(uid, gid, Node::MODE_WRITE) {
            return Err(Error::new(EACCES));
        }
        let parent_path = parent_resource.path();

        let mut url_buf = [0u8; redox_path::PATH_MAX];
        let url_len = other_scheme_fd.fpath(&mut url_buf)?;
        let redox_path =
            RedoxPath::from_absolute_buf(&url_buf, url_len).ok_or(Error::new(EINVAL))?;
        let (_, path) = redox_path.as_parts().ok_or(Error::new(EINVAL))?;
        let (_, Some(last_part)) = path.dirname_split() else {
            return Err(Error::new(EINVAL));
        };

        let (resource, node_id) = {
            let stat = other_scheme_fd.stat()?;
            let mode_type = stat.st_mode as u16 & Node::MODE_TYPE;

            let flags = 0o777;
            let node_ptr = self.fs.tx(|tx| {
                if tx
                    .find_node(parent_resource_ptr, last_part.as_ref())
                    .is_ok()
                {
                    // If the file already exists, we cannot create it again
                    return Err(Error::new(EEXIST));
                }

                let ctime = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
                let mut node = tx.create_node(
                    parent_resource_ptr,
                    last_part.as_ref(),
                    mode_type | (flags as u16 & Node::MODE_PERM),
                    ctime.as_secs(),
                    ctime.subsec_nanos(),
                )?;
                let node_ptr = node.ptr();
                if node.data().uid() != uid || node.data().gid() != gid {
                    node.data_mut().set_uid(uid);
                    node.data_mut().set_gid(gid);
                    tx.sync_tree(node)?;
                }
                Ok(node_ptr)
            })?;

            let file_path = format!("{parent_path}/{last_part}");
            let node_id = node_ptr.id();

            (
                FileResource::new(file_path, Some(parent_resource_ptr), node_ptr, flags, uid),
                node_id,
            )
        };

        let node_ptr = (&resource as &'_ dyn Resource<D>).node_ptr();
        {
            let fmap_info = self
                .fmap
                .entry(node_ptr.id())
                .or_insert_with(FileMmapInfo::new);
            if !fmap_info.in_use() {
                // Ferric Oxide: see `FileMmapInfo::invalidate`.
                fmap_info.invalidate();
                // Notify filesystem of open
                self.fs.tx(|tx| tx.on_open_node(node_ptr))?;
            }
            fmap_info.open_fds += 1;
        }

        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        self.handles
            .insert(id, Handle::ResourceFile((resource, PhantomData)));
        self.other_scheme_fd_map.insert(node_id, other_scheme_fd);
        Ok(new_fd)
    }

    fn call(
        &mut self,
        id: usize,
        payload: &mut [u8],
        metadata: &[u64],
        ctx: &CallerCtx,
    ) -> Result<usize> {
        // Ferric Oxide: fill records the page cache's pump thread forwards from the kernel,
        // through the one description numbered `PUMP_HANDLE`, which only RedoxFS's socket
        // can make. They cannot put bytes in the cache that are not the file's anyway, since
        // RedoxFS reads the pages itself and the kernel takes an answer only for pages it is
        // filling.
        if metadata.first() == Some(&ferric_pcache::client::FORWARDED_RECORDS.to_native()) {
            if id != super::pcache::PUMP_HANDLE || ctx.uid != 0 {
                return Err(Error::new(EPERM));
            }
            if let Some(pcache) = &mut self.pcache {
                pcache.fill(&mut self.fs, &mut self.fmap, payload);
            }
            return Ok(0);
        }
        // Ferric Oxide: the page cache's writeback timer, through the same description.
        if metadata.first() == Some(&ferric_pcache::client::FLUSH_DUE.to_native()) {
            if id != super::pcache::PUMP_HANDLE || ctx.uid != 0 {
                return Err(Error::new(EPERM));
            }
            if let Some(pcache) = &mut self.pcache {
                pcache.flush_due(&mut self.fs, &mut self.fmap);
            }
            return Ok(0);
        }
        let Some(verb) = FsCall::try_from_raw(metadata[0] as usize) else {
            return Err(Error::new(EINVAL));
        };
        match verb {
            FsCall::Connect => self.handle_connect(id, payload),
            _ => Err(Error::new(EOPNOTSUPP)),
        }
    }

    fn std_fs_call(
        &mut self,
        id: usize,
        kind: StdFsCallKind,
        _payload: &mut [u8],
        metadata: StdFsCallMeta,
        ctx: &CallerCtx,
    ) -> Result<usize> {
        match kind {
            StdFsCallKind::Fchown => {
                let (new_uid, new_gid) = (metadata.arg1 as u32, metadata.arg2 >> 32 as u32);
                let (_pid, uid, gid) = get_uid_gid_from_pid(&self.proc_creds_capability, ctx.pid)?;
                if uid != 0 && (uid != ctx.uid || gid != ctx.gid) {
                    return Err(Error::new(EPERM));
                }
                self.fchown(id, new_uid, new_gid as u32, ctx).map(|_| 0)
            }
            /* TODO: Support Unlinkat using std_fs_call
            Unlinkat => {
                let path = unsafe { str::from_utf8_unchecked(payload) };
                let flags = metadata.arg1;
                let dir_node_ptr = match self.handles.get(&id).ok_or(Error::new(EBADF))? {
                    // If pathname is absolute, then dirfd is ignored.
                    Handle::Resource(dir_resource) if !path.starts_with('/') => {
                        // only allow dirresource as base for openat
                        dir_resource.node_ptr()
                    }
                    _ => TreePtr::root(),
                };
                let (_pid, uid, gid) = get_uid_gid_from_pid(&self.proc_creds_capability, ctx.pid)?;
                self.unlink_internal(dir_node_ptr, path, *flags as usize, uid, gid)
                    .map(|_| 0)
            }
            */
            _ => Err(Error::new(EOPNOTSUPP)),
        }
    }

    fn inode(&self, id: usize) -> Result<usize> {
        let resource = Handle::get_resource(self.handles.get(&id))?;
        Ok(resource.node_ptr().id() as usize)
    }
}

fn get_uid_gid_from_pid(cap_fd: &Fd, target_pid: usize) -> Result<(u32, u32, u32)> {
    let mut buffer = [0u8; mem::size_of::<libredox::protocol::ProcMeta>()];
    let _ = libredox::call::get_proc_credentials(cap_fd.raw(), target_pid, &mut buffer).map_err(
        |e| {
            eprintln!(
                "Failed to get process credentials for pid {}: {:?}",
                target_pid, e
            );
            Error::new(EINVAL)
        },
    )?;
    let mut cursor = 0;
    let pid = read_u32(&buffer, cursor)?;
    cursor += mem::size_of::<u32>() * 3;
    let uid = read_u32(&buffer, cursor)?;
    cursor += mem::size_of::<u32>() * 3;
    let gid = read_u32(&buffer, cursor)?;
    Ok((pid, uid, gid))
}

fn read_u32(buffer: &[u8], offset: usize) -> Result<u32> {
    let bytes = buffer
        .get(offset..offset + 4)
        .ok_or_else(|| Error::new(EINVAL))?;

    crate::wire::read_le::<u32>(bytes)
        .map(u32::from)
        .ok_or_else(|| Error::new(EINVAL))
}
