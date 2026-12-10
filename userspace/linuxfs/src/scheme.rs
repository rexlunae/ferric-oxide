//! Redox scheme server adapter for any [`VirtualFs`] implementation.
//!
//! Registers the scheme via `redox_scheme::scheme::register_sync_scheme`,
//! signals readiness to `init` (`INIT_NOTIFY` pipe for `type = "notify"` units)
//! and to `ferric_ready` (`FERRIC_READY=stdout`), and dispatches synchronous
//! scheme requests until the socket closes.

use ferric_abi::new_fd::APPENDS;
use redox_scheme::scheme::{SchemeState, SchemeSync, register_sync_scheme};
use redox_scheme::{CallerCtx, OpenResult, RequestKind, Response, SignalBehavior, Socket};
use syscall::data::{Stat, StatVfs};
use syscall::dirent::{DirEntry, DirentBuf};
use syscall::error::{EINVAL, EOPNOTSUPP};
use syscall::flag::{EventFlags, MapFlags, MunmapFlags};
use syscall::schemev2::NewFdFlags;
use thiserror::Error;

use crate::vfs::{Caller, FsError, VirtualFs};

/// Errors returned while registering or serving a Linux ABI scheme daemon.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum ServeError {
    /// Failed to create the Redox scheme socket.
    #[error("cannot create scheme socket")]
    Socket(#[source] syscall::Error),
    /// Failed to register the scheme name in the current namespace.
    #[error("cannot register scheme {name}")]
    Register {
        /// Scheme name that failed to register.
        name: String,
        /// Underlying kernel error.
        #[source]
        source: syscall::Error,
    },
    /// Failed to signal readiness to `init` or `ferric-ready`.
    #[error("cannot notify starter of scheme readiness")]
    Notify(#[source] std::io::Error),
    /// Scheme socket I/O failed while reading or replying to a request.
    #[error("scheme socket request failed")]
    Request(#[source] syscall::Error),
}

struct Adapter<F: VirtualFs> {
    fs: F,
    mounted: String,
}

fn map_err(err: FsError) -> syscall::Error {
    syscall::Error::new(err.errno())
}

fn caller_from_ctx(ctx: &CallerCtx) -> Caller {
    Caller::new(ctx.pid, ctx.uid, ctx.gid)
}

impl<F: VirtualFs> SchemeSync for Adapter<F> {
    fn scheme_root(&mut self) -> syscall::Result<usize> {
        self.fs.open_root().map_err(map_err)
    }

    fn openat(
        &mut self,
        dirfd: usize,
        path: &str,
        flags: usize,
        _fcntl_flags: u32,
        ctx: &CallerCtx,
    ) -> syscall::Result<OpenResult> {
        let number = self
            .fs
            .open_relative(dirfd, path, flags, caller_from_ctx(ctx))
            .map_err(map_err)?;
        let mut fd_flags = NewFdFlags::POSITIONED;
        if self.fs.supports_append(number) {
            fd_flags |= NewFdFlags::from_bits_retain(APPENDS);
        }
        Ok(OpenResult::ThisScheme {
            number,
            flags: fd_flags,
        })
    }

    fn unlinkat(
        &mut self,
        dirfd: usize,
        path: &str,
        flags: usize,
        ctx: &CallerCtx,
    ) -> syscall::Result<()> {
        self.fs
            .unlink(dirfd, path, flags, caller_from_ctx(ctx))
            .map_err(map_err)
    }

    fn inode(&self, id: usize) -> syscall::Result<usize> {
        let ino = self.fs.stat(id).map_err(map_err)?.st_ino;
        usize::try_from(ino).map_err(|_| syscall::Error::new(EINVAL))
    }

    fn read(
        &mut self,
        id: usize,
        buf: &mut [u8],
        offset: u64,
        fcntl_flags: u32,
        _ctx: &CallerCtx,
    ) -> syscall::Result<usize> {
        self.fs
            .read_with_flags(id, offset, buf, fcntl_flags)
            .map_err(map_err)
    }

    fn write(
        &mut self,
        id: usize,
        buf: &[u8],
        offset: u64,
        fcntl_flags: u32,
        _ctx: &CallerCtx,
    ) -> syscall::Result<usize> {
        self.fs
            .write_with_flags(id, offset, buf, fcntl_flags)
            .map_err(map_err)
    }

    fn mmap_prep(
        &mut self,
        id: usize,
        offset: u64,
        size: usize,
        flags: MapFlags,
        _ctx: &CallerCtx,
    ) -> syscall::Result<usize> {
        self.fs.mmap_prep(id, offset, size, flags).map_err(map_err)
    }

    fn munmap(
        &mut self,
        id: usize,
        offset: u64,
        size: usize,
        _flags: MunmapFlags,
        _ctx: &CallerCtx,
    ) -> syscall::Result<()> {
        self.fs.munmap(id, offset, size).map_err(map_err)
    }

    fn fsize(&mut self, id: usize, _ctx: &CallerCtx) -> syscall::Result<u64> {
        Ok(self.fs.stat(id).map_err(map_err)?.st_size)
    }

    fn ftruncate(&mut self, id: usize, len: u64, _ctx: &CallerCtx) -> syscall::Result<()> {
        self.fs.truncate(id, len).map_err(map_err)
    }

    fn fpath(&mut self, id: usize, buf: &mut [u8], _ctx: &CallerCtx) -> syscall::Result<usize> {
        let path = self.fs.path(id).map_err(map_err)?;
        let tail = if path == "/" { "" } else { path };
        let full = format!("{}{tail}", self.mounted);
        let bytes = full.as_bytes();
        let n = bytes.len().min(buf.len());
        buf[..n].copy_from_slice(&bytes[..n]);
        Ok(n)
    }

    fn fstat(&mut self, id: usize, stat: &mut Stat, _ctx: &CallerCtx) -> syscall::Result<()> {
        *stat = self.fs.stat(id).map_err(map_err)?;
        Ok(())
    }

    fn fstatvfs(&mut self, id: usize, stat: &mut StatVfs, _ctx: &CallerCtx) -> syscall::Result<()> {
        *stat = self.fs.statvfs(id).map_err(map_err)?;
        Ok(())
    }

    fn fcntl(
        &mut self,
        id: usize,
        _cmd: usize,
        _arg: usize,
        _ctx: &CallerCtx,
    ) -> syscall::Result<usize> {
        self.fs.stat(id).map(|_| 0).map_err(map_err)
    }

    fn fsync(&mut self, id: usize, _ctx: &CallerCtx) -> syscall::Result<()> {
        self.fs.stat(id).map(|_| ()).map_err(map_err)
    }

    fn call(
        &mut self,
        id: usize,
        payload: &mut [u8],
        metadata: &[u64],
        ctx: &CallerCtx,
    ) -> syscall::Result<usize> {
        self.fs
            .call(id, payload, metadata, caller_from_ctx(ctx))
            .map_err(map_err)
    }

    fn fevent(
        &mut self,
        id: usize,
        flags: EventFlags,
        _ctx: &CallerCtx,
    ) -> syscall::Result<EventFlags> {
        self.fs.fevent(id, flags).map_err(map_err)
    }

    fn getdents<'buf>(
        &mut self,
        id: usize,
        mut buf: DirentBuf<&'buf mut [u8]>,
        opaque_offset: u64,
    ) -> syscall::Result<DirentBuf<&'buf mut [u8]>> {
        let entries = self.fs.entries(id).map_err(map_err)?;
        let skip = usize::try_from(opaque_offset).unwrap_or(usize::MAX);
        for (index, entry) in entries.iter().enumerate().skip(skip) {
            let res = buf.entry(DirEntry {
                inode: entry.ino,
                next_opaque_id: u64::try_from(index + 1).unwrap_or(u64::MAX),
                name: &entry.name,
                kind: entry.kind.dirent_kind(),
            });
            match res {
                Ok(()) => {}
                Err(err) if err.errno == EINVAL && index > skip => break,
                Err(err) => return Err(err),
            }
        }
        Ok(buf)
    }
}

/// Signals readiness on `INIT_NOTIFY` (used by Redox `init` `type = "notify"`
/// services) and `FERRIC_READY=stdout`.
fn notify_ready() -> Result<(), ServeError> {
    if let Ok(fd_str) = std::env::var("INIT_NOTIFY")
        && let Ok(fd) = fd_str.parse::<usize>()
    {
        let _ = libredox::call::write(fd, &[0u8]);
        let _ = libredox::call::close(fd);
    }
    let _ = ferric_ready::notify().map_err(ServeError::Notify)?;
    Ok(())
}

/// Registers `fs` under `scheme_name`, notifies `init` / `ferric-ready`, and
/// serves requests until the scheme socket closes.
///
/// # Errors
///
/// Returns [`ServeError`] if socket creation, scheme registration, readiness
/// notification, or request processing fails.
pub fn serve_forever<F: VirtualFs>(fs: F, scheme_name: &str) -> Result<(), ServeError> {
    let socket = Socket::create().map_err(ServeError::Socket)?;
    let mut adapter = Adapter {
        fs,
        mounted: format!("/scheme/{scheme_name}"),
    };
    register_sync_scheme(&socket, scheme_name, &mut adapter).map_err(|source| {
        ServeError::Register {
            name: scheme_name.to_owned(),
            source,
        }
    })?;
    notify_ready()?;

    let mut state = SchemeState::new();
    loop {
        let Some(request) = socket
            .next_request(SignalBehavior::Restart)
            .map_err(ServeError::Request)?
        else {
            return Ok(());
        };
        let response = match request.kind() {
            RequestKind::Call(call) => call.handle_sync(&mut adapter, &mut state),
            RequestKind::SendFd(sendfd) => {
                Response::new(Err(syscall::Error::new(EOPNOTSUPP)), sendfd)
            }
            RequestKind::OnClose { id } => {
                adapter.fs.close(id);
                state.on_close(id);
                continue;
            }
            _ => continue,
        };
        if !socket
            .write_response(response, SignalBehavior::Restart)
            .map_err(ServeError::Request)?
        {
            return Ok(());
        }
    }
}

/// Lists non-dot entry names in a Redox directory (such as `/scheme` or
/// `/scheme/pci`).
#[must_use]
pub fn list_dir_names(dir: &str) -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut names = Vec::new();
    for entry in entries.flatten() {
        if let Some(name) = entry.file_name().to_str()
            && !name.is_empty()
            && name != "."
            && name != ".."
        {
            names.push(name.to_owned());
        }
    }
    names.sort();
    names
}
