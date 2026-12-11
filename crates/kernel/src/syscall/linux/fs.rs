//! Tier 1 Linux ABI filesystem, path, stat, directory, and memory-remap
//! syscalls (`x86_64` and `aarch64`), gated by `kernel.linux_abi`.
//!
//! Routes Linux paths across Ferric Oxide's namespace (`ns_fd` / `initnsmgr`),
//! working directory (`cwd_fd`), and cross-scheme symlinks (`EXDEV` external
//! handles) using only safe kernel primitives.

use alloc::{format, string::String, sync::Arc, vec};
use core::mem::size_of;

use ferric_linux_abi::{
    arch::{aarch64, x86_64, Arch},
    errno::LinuxErrno,
    fs::{
        classify_dev_path, fs_magic_for_scheme, normalize_posix_path, redox_fpath_to_linux,
        route_linux_path, DevNode, LinuxMountTarget, LinuxStatfs,
    },
    types::{
        encode_linux_dirent64, linux_open_flags_to_redox, Statx, StatxTimestamp, AT_EACCESS,
        AT_EMPTY_PATH, AT_FDCWD, AT_REMOVEDIR, AT_SYMLINK_FOLLOW, AT_SYMLINK_NOFOLLOW, F_OK,
        MREMAP_DONTUNMAP, MREMAP_FIXED, MREMAP_MAYMOVE, O_ACCMODE, O_CREAT, O_EXCL, O_PATH,
        O_RDONLY, O_TRUNC, O_WRONLY, R_OK, STATX_BASIC_STATS, UTIME_NOW, UTIME_OMIT, W_OK, X_OK,
    },
};
use syscall::{
    data::{Map, Stat, TimeSpec},
    dirent::DirentHeader,
    flag::{
        MapFlags, MremapFlags, MODE_DIR, MODE_PERM, MODE_TYPE, O_ACCMODE as REDOX_O_ACCMODE,
        O_WRONLY as REDOX_O_WRONLY,
    },
    EACCES, EBADF, ENOSYS, EOPNOTSUPP, EXDEV, O_CREAT as REDOX_O_CREAT,
    O_DIRECTORY as REDOX_O_DIRECTORY, O_EXCL as REDOX_O_EXCL, O_NOFOLLOW as REDOX_O_NOFOLLOW,
    O_RDONLY as REDOX_O_RDONLY, O_STAT as REDOX_O_STAT, O_SYMLINK as REDOX_O_SYMLINK,
};

use crate::{
    context::{
        self,
        file::{FileDescription, FileDescriptor, InternalFlags, LockedFileDescription},
        memory::{AddrSpace, Provider},
    },
    memory::{Page, VirtualAddress, PAGE_SIZE},
    scheme::{
        memory::{MemoryScheme, MemoryType},
        FileHandle, OpenResult, StrOrBytes,
    },
    sync::{CleanLockToken, RwLock},
    syscall::{
        error::Error,
        fs::{description_op, file_description, release_description},
        funmap, mremap,
        usercopy::UserSlice,
    },
};

use super::{align_up_page, map_err, LinuxResult};

const PATH_MAX: usize = PAGE_SIZE;
const SYMLOOP_MAX: usize = 40;
const REDOX_O_CLOEXEC_UPPER: usize = 0x0100_0000;

/// Copies a NUL-terminated UTF-8 path from user memory without reading past
/// page boundaries into unmapped pages.
pub(super) fn read_user_cstr(ptr: usize) -> LinuxResult<String> {
    if ptr == 0 {
        return Err(LinuxErrno::EFAULT);
    }
    let mut out = vec::Vec::new();
    let mut cur = ptr;
    let mut chunk_buf = [0u8; 256];
    while out.len() < PATH_MAX {
        let page_rem = PAGE_SIZE.saturating_sub(cur % PAGE_SIZE);
        let max_left = PATH_MAX.saturating_sub(out.len());
        let step = page_rem.min(chunk_buf.len()).min(max_left);
        if step == 0 {
            break;
        }
        let slice = UserSlice::ro(cur, step).map_err(map_err)?;
        let buf = chunk_buf.get_mut(..step).ok_or(LinuxErrno::EINVAL)?;
        slice.copy_to_slice(buf).map_err(map_err)?;
        if let Some(nul_pos) = buf.iter().position(|&b| b == 0) {
            if let Some(prefix) = buf.get(..nul_pos) {
                out.extend_from_slice(prefix);
            }
            return String::from_utf8(out).map_err(|_| LinuxErrno::EINVAL);
        }
        out.extend_from_slice(buf);
        cur = cur.checked_add(step).ok_or(LinuxErrno::EFAULT)?;
    }
    Err(LinuxErrno::ENAMETOOLONG)
}

fn current_ns_cwd(
    token: &mut CleanLockToken,
) -> (Option<FileHandle>, Option<FileHandle>, String, String, u32) {
    let ctx_lock = context::current();
    let guard = ctx_lock.read(token.token());
    let cwd = if guard.linux.cwd_path.is_empty() {
        String::from("/")
    } else {
        guard.linux.cwd_path.clone()
    };
    (
        guard.linux.ns_fd,
        guard.linux.cwd_fd,
        cwd,
        guard.linux.root_prefix.clone(),
        guard.linux.umask,
    )
}

/// Opens a scheme root handle (such as `"/scheme/file"` or `"/scheme/zero"`)
/// through the context's `ns_fd` (`initnsmgr`).
fn open_scheme_root(
    ns_fd: FileHandle,
    scheme_name: &str,
    token: &mut CleanLockToken,
) -> LinuxResult<Arc<LockedFileDescription>> {
    let ns_desc = file_description(ns_fd, token).map_err(map_err)?;
    let caller_ctx = context::current().read(token.token()).caller_ctx();
    let scheme_path = format!("/scheme/{scheme_name}");
    let res = description_op(ns_desc, token, |scheme, _, desc, token| {
        let open_res = scheme.kopenat(
            desc.number,
            StrOrBytes::from_str(&scheme_path),
            REDOX_O_DIRECTORY | REDOX_O_CLOEXEC_UPPER,
            0,
            caller_ctx,
            token,
        )?;
        Ok(match open_res {
            OpenResult::SchemeLocal(number, internal_flags) => {
                Arc::new(RwLock::new(FileDescription {
                    offset: 0,
                    internal_flags,
                    scheme_ref: desc.scheme_ref.clone(),
                    number,
                    flags: (REDOX_O_DIRECTORY | REDOX_O_CLOEXEC_UPPER) as u32,
                }))
            }
            OpenResult::External(ext_desc) => ext_desc,
        })
    });
    res.map_err(map_err)
}

/// Opens `rel_path` directly on an already-open directory/scheme-root
/// `base_desc`, returning the new `Arc<LockedFileDescription>`.
fn open_on_desc(
    base_desc: &Arc<LockedFileDescription>,
    rel_path: &str,
    redox_flags: usize,
    redox_fcntl_flags: u32,
    token: &mut CleanLockToken,
) -> Result<Arc<LockedFileDescription>, Error> {
    let caller_ctx = context::current().read(token.token()).caller_ctx();
    let (scheme, base_num) = {
        let d = base_desc.read(token.token());
        (d.scheme_ref.upgrade()?, d.number)
    };
    let open_res = scheme.kopenat(
        base_num,
        StrOrBytes::from_str(rel_path),
        redox_flags,
        redox_fcntl_flags,
        caller_ctx,
        token,
    )?;
    Ok(match open_res {
        OpenResult::SchemeLocal(number, internal_flags) => Arc::new(RwLock::new(FileDescription {
            offset: 0,
            internal_flags,
            scheme_ref: scheme.downgrade(),
            number,
            flags: redox_flags as u32,
        })),
        OpenResult::External(ext_desc) => ext_desc,
    })
}

/// Reads the canonical external target path when `kopenat` returns `EXDEV` on
/// a cross-scheme symlink (e.g. `/tmp` -> `/scheme/tmp` or `/dev/zero` ->
/// `/scheme/zero`).
fn resolve_exdev_target(
    base_desc: &Arc<LockedFileDescription>,
    rel_path: &str,
    token: &mut CleanLockToken,
) -> LinuxResult<String> {
    let sym_desc = open_on_desc(
        base_desc,
        rel_path,
        REDOX_O_SYMLINK | REDOX_O_RDONLY,
        0,
        token,
    )
    .map_err(map_err)?;
    let mut path_buf = vec![0u8; PATH_MAX];
    // Read the symlink payload first (`devfs`/`procfs`/`sysfs` and regular
    // RedoxFS symlinks store their target as the symlink's readable contents).
    // Only fall back to `fpath_kernel` when `read_kernel` fails (for example
    // RedoxFS `Handle::ResourceExternal`, which returns `EXDEV` on read and
    // exposes the external target via `fpath`) or returns zero bytes.
    let read_res = {
        let (scheme, num) = {
            let d = sym_desc.read(token.token());
            (d.scheme_ref.upgrade().map_err(map_err), d.number)
        };
        match scheme {
            Ok(s) => match s.read_kernel(num, &mut path_buf, 0, 0, token) {
                Ok(n) if n > 0 => Ok(n),
                _ => s.fpath_kernel(num, &mut path_buf, token),
            },
            Err(_) => Err(Error::new(EBADF)),
        }
    };
    release_description(sym_desc, token);
    let n = read_res.map_err(map_err)?;
    let slice = path_buf.get(..n).ok_or(LinuxErrno::EINVAL)?;
    let raw = core::str::from_utf8(slice)
        .map_err(|_| LinuxErrno::EINVAL)?
        .trim_end_matches('\0');
    Ok(String::from(raw))
}

/// Splits a Redox scheme path (`/scheme/<name>[/<rel>]` or `<name>:<rel>`)
/// into `(scheme_name, rel_path)` when present.
fn split_explicit_scheme(path: &str) -> Option<(&str, &str)> {
    if let Some(rest) = path.strip_prefix("/scheme/") {
        return Some(match rest.split_once('/') {
            Some((scheme, rel)) => (scheme, rel.trim_start_matches('/')),
            None => (rest, ""),
        });
    }
    if !path.starts_with('/')
        && let Some((scheme, rel)) = path.split_once(':')
        && !scheme.is_empty()
        && !scheme.contains('/')
    {
        return Some((scheme, rel.trim_start_matches('/')));
    }
    None
}

/// Maps a normalized absolute Linux path to `(scheme_name, rel_path, fallback_file_rel)`.
///
/// When `root_prefix` is non-empty (set via `chroot(2)` or sysroot namespace
/// binding), root-filesystem lookups resolve inside `root_prefix` — supporting
/// both directory prefixes (e.g. `"/var/linux-root"` or `"/tmp/sysroot"`) and
/// explicit scheme roots (e.g. `"/scheme/ext4-linux"`) — while `/proc`, `/sys`,
/// `/dev`, `/tmp`, and `/run` remain bind-shared across the system.
fn route_abs_to_scheme(abs_path: &str, root_prefix: &str) -> (String, String, Option<String>) {
    if let Some((scheme, rel)) = split_explicit_scheme(abs_path) {
        return (String::from(scheme), String::from(rel), None);
    }

    let root_route = |p: &str| -> (String, String, Option<String>) {
        let trimmed = p.trim_start_matches('/');
        if root_prefix.is_empty() || root_prefix == "/" {
            return (String::from("file"), String::from(trimmed), None);
        }
        let pref = root_prefix.trim_end_matches('/');
        let joined = if trimmed.is_empty() {
            String::from(pref)
        } else {
            format!("{pref}/{trimmed}")
        };
        route_abs_to_scheme(&joined, "")
    };

    let fallback_file_rel = |p: &str| -> Option<String> {
        let (scheme, rel, fb) = root_route(p);
        if scheme == "file" {
            Some(rel)
        } else {
            fb
        }
    };

    match route_linux_path(abs_path) {
        LinuxMountTarget::Dev(rel) => match classify_dev_path(rel) {
            Some(DevNode::Null) => (
                String::from("null"),
                String::new(),
                fallback_file_rel(abs_path),
            ),
            Some(DevNode::Zero) => (
                String::from("zero"),
                String::new(),
                fallback_file_rel(abs_path),
            ),
            Some(DevNode::Random) if rel == "urandom" => (
                String::from("rand"),
                String::from("urandom"),
                fallback_file_rel(abs_path),
            ),
            Some(DevNode::Random) => (
                String::from("rand"),
                String::new(),
                fallback_file_rel(abs_path),
            ),
            _ => (
                String::from("dev"),
                String::from(rel),
                fallback_file_rel(abs_path),
            ),
        },
        LinuxMountTarget::Proc(rel) => (
            String::from("procfs"),
            String::from(rel),
            fallback_file_rel(abs_path),
        ),
        LinuxMountTarget::Sys(rel) => (
            String::from("sysfs"),
            String::from(rel),
            fallback_file_rel(abs_path),
        ),
        LinuxMountTarget::Tmpfs { mount, relative } => (
            String::from(mount),
            String::from(relative),
            fallback_file_rel(abs_path),
        ),
        LinuxMountTarget::RootFs(_) => root_route(abs_path),
    }
}

/// Converts a raw Redox `fpath` string into a Linux path visible inside
/// `root_prefix` (stripping a chroot directory or `/scheme/<rootfs>` prefix so
/// `getcwd(2)` and `/proc/self/cwd` stay rooted at `"/"`).
fn fpath_to_linux_in_root(raw_fpath: &str, root_prefix: &str) -> String {
    let trimmed = raw_fpath.trim_end_matches('\0');
    let pref = root_prefix.trim_end_matches('/');
    if !pref.is_empty() && pref != "/" {
        if let Some((root_scheme, root_sub)) = split_explicit_scheme(pref) {
            if let Some((f_scheme, f_rel)) = split_explicit_scheme(trimmed)
                && f_scheme == root_scheme
            {
                let sub = root_sub.trim_matches('/');
                let rel = f_rel.trim_matches('/');
                if sub.is_empty() {
                    return if rel.is_empty() {
                        String::from("/")
                    } else {
                        format!("/{rel}")
                    };
                }
                if rel == sub {
                    return String::from("/");
                }
                if let Some(after) = rel.strip_prefix(sub).and_then(|s| s.strip_prefix('/')) {
                    return format!("/{after}");
                }
            }
        } else {
            let outer = redox_fpath_to_linux(trimmed);
            if outer == pref {
                return String::from("/");
            }
            if let Some(after) = outer.strip_prefix(pref).and_then(|s| s.strip_prefix('/')) {
                return format!("/{after}");
            }
            return outer;
        }
    }
    redox_fpath_to_linux(trimmed)
}

/// Extracts the Redox scheme name from a raw `fpath` (such as
/// `"/scheme/procfs/meminfo"` or `"ext4-linux:/etc/os-release"`).
fn scheme_name_from_fpath(raw_fpath: &str) -> &str {
    let trimmed = raw_fpath.trim_end_matches('\0');
    if let Some((scheme, _)) = split_explicit_scheme(trimmed) {
        return scheme;
    }
    if let Some((scheme, _)) = trimmed.split_once(':')
        && !scheme.is_empty()
        && !scheme.contains('/')
    {
        return scheme;
    }
    "file"
}

/// Recognizes process-self file descriptor alias paths (`/proc/self/fd/<n>`,
/// `/proc/<own_pid>/fd/<n>`, `/dev/fd/<n>`, `/dev/stdin`, `/dev/stdout`,
/// `/dev/stderr`) and returns the referenced lower file descriptor number.
fn parse_own_fd_alias(abs_path: &str, own_pid: usize) -> Option<usize> {
    match abs_path {
        "/dev/stdin" => return Some(0),
        "/dev/stdout" => return Some(1),
        "/dev/stderr" => return Some(2),
        _ => {}
    }
    if let Some(rest) = abs_path.strip_prefix("/dev/fd/")
        && !rest.contains('/')
    {
        return rest.parse::<usize>().ok();
    }
    if let Some(rest) = abs_path.strip_prefix("/proc/self/fd/")
        && !rest.contains('/')
    {
        return rest.parse::<usize>().ok();
    }
    if let Some(rest) = abs_path.strip_prefix("/proc/") {
        let (pid_str, tail) = rest.split_once("/fd/")?;
        if !tail.contains('/') && pid_str.parse::<usize>().ok() == Some(own_pid) {
            return tail.parse::<usize>().ok();
        }
    }
    None
}

/// Recognizes `/proc/self/<leaf>` or `/proc/<own_pid>/<leaf>` for a single
/// leaf component (`"exe"` or `"cwd"`).
fn is_own_proc_leaf(abs_path: &str, own_pid: usize, leaf: &str) -> bool {
    if let Some(rest) = abs_path.strip_prefix("/proc/self/") {
        return rest == leaf;
    }
    if let Some(rest) = abs_path.strip_prefix("/proc/")
        && let Some((pid_str, tail)) = rest.split_once('/')
    {
        return tail == leaf && pid_str.parse::<usize>().ok() == Some(own_pid);
    }
    false
}

/// Reads the raw Redox `fpath` of an already-open description, preserving
/// scheme errors (such as `ENOENT` on an unlinked directory).
fn raw_fpath_of(
    desc: &Arc<LockedFileDescription>,
    token: &mut CleanLockToken,
) -> LinuxResult<String> {
    let mut fbuf = vec![0u8; PATH_MAX];
    let (scheme, num) = {
        let d = desc.read(token.token());
        (d.scheme_ref.upgrade().map_err(map_err)?, d.number)
    };
    let flen = scheme
        .fpath_kernel(num, &mut fbuf, token)
        .map_err(map_err)?;
    let s = fbuf
        .get(..flen)
        .and_then(|b| core::str::from_utf8(b).ok())
        .ok_or(LinuxErrno::EINVAL)?
        .trim_end_matches('\0');
    if s.is_empty() {
        return Err(LinuxErrno::ENOENT);
    }
    Ok(String::from(s))
}

/// Resolves the canonical Linux pathname of an open [`LockedFileDescription`]
/// relative to the current process's root prefix.
pub(super) fn linux_path_of_description(
    desc: &Arc<LockedFileDescription>,
    token: &mut CleanLockToken,
) -> LinuxResult<String> {
    let root_prefix = context::current()
        .read(token.token())
        .linux
        .root_prefix
        .clone();
    let raw = raw_fpath_of(desc, token)?;
    Ok(fpath_to_linux_in_root(&raw, &root_prefix))
}

/// Opens the target of an `AT_EMPTY_PATH` operation: the retained working
/// directory handle (or normalized cached cwd) when `dirfd == AT_FDCWD`, or the
/// descriptor identified by `dirfd`.
fn open_empty_path_target(
    dirfd: i32,
    token: &mut CleanLockToken,
) -> LinuxResult<Arc<LockedFileDescription>> {
    if dirfd == AT_FDCWD {
        let (_, cwd_fd_opt, cached_cwd, _, _) = current_ns_cwd(token);
        if let Some(cwd_fd) = cwd_fd_opt {
            return file_description(cwd_fd, token).map_err(map_err);
        }
        open_linux_description(AT_FDCWD, &cached_cwd, REDOX_O_STAT, 0, token)
    } else {
        let fd = super::lower_fd(dirfd as usize)?;
        file_description(fd, token).map_err(map_err)
    }
}

/// Returns `true` when `path` contains a complete `..` path component (not a
/// substring like `build..old`).
#[inline]
fn has_parent_component(path: &str) -> bool {
    path.split('/').any(|comp| comp == "..")
}

/// Returns `true` when `path` requires the resolved target to be a directory
/// under POSIX/Linux rules (trailing `/` or final `.` component such as `/.`).
#[inline]
fn requires_directory(path: &str) -> bool {
    if path == "/" {
        return false;
    }
    if path.ends_with('/') {
        return true;
    }
    matches!(path.rsplit('/').next(), Some("."))
}

/// Strips trailing `/` and `/.` components to inspect the underlying target
/// path without mutating it.
fn strip_trailing_dir_markers(path: &str) -> &str {
    let mut cur = path;
    loop {
        let trimmed = cur.trim_end_matches('/');
        if trimmed.is_empty() {
            return "/";
        }
        if let Some(prefix) = trimmed.strip_suffix("/.") {
            cur = if prefix.is_empty() { "/" } else { prefix };
            continue;
        }
        return trimmed;
    }
}

/// Returns the live Linux working directory path by querying `cwd_fd`'s
/// current `fpath` (so renames of the working directory are immediately
/// reflected), falling back to the cached path only when `cwd_fd` is absent.
fn live_cwd_path(
    cwd_fd_opt: Option<FileHandle>,
    cached_cwd: &str,
    root_prefix: &str,
    token: &mut CleanLockToken,
) -> LinuxResult<String> {
    if let Some(cwd_fd) = cwd_fd_opt
        && let Ok(cwd_desc) = file_description(cwd_fd, token)
    {
        let live = raw_fpath_of(&cwd_desc, token).map(|s| fpath_to_linux_in_root(&s, root_prefix));
        release_description(cwd_desc, token);
        return live;
    }
    if cached_cwd.is_empty() {
        Ok(String::from("/"))
    } else {
        Ok(String::from(cached_cwd))
    }
}

/// Splits a raw POSIX path into `(parent_dir, leaf_name, had_trailing_slash)`
/// without collapsing `..` lexically or discarding trailing-slash constraints.
fn split_parent_leaf_raw(raw_path: &str) -> LinuxResult<(&str, &str, bool)> {
    if raw_path.is_empty() {
        return Err(LinuxErrno::ENOENT);
    }
    let had_trailing_slash = raw_path.ends_with('/');
    let trimmed = raw_path.trim_end_matches('/');
    if trimmed.is_empty() {
        // Root `/` itself cannot be unlinked or renamed.
        return Err(LinuxErrno::EBUSY);
    }
    let (parent_raw, leaf) = match trimmed.rsplit_once('/') {
        Some(("", name)) => ("/", name),
        Some((p, name)) => (p, name),
        None => (".", trimmed),
    };
    if leaf.is_empty() || leaf == "." || leaf == ".." {
        return Err(LinuxErrno::EINVAL);
    }
    Ok((parent_raw, leaf, had_trailing_slash))
}

/// Walks a directory path component-by-component in filesystem order whenever
/// `..` is present so symlinks and missing/non-directory intermediate segments
/// follow Linux semantics rather than lexical collapse.
fn resolve_dir_components(
    start_dirfd: i32,
    raw_dir: &str,
    token: &mut CleanLockToken,
) -> LinuxResult<Arc<LockedFileDescription>> {
    if !has_parent_component(raw_dir) {
        if raw_dir == "." {
            if start_dirfd == AT_FDCWD {
                let (_, cwd_fd_opt, _, _, _) = current_ns_cwd(token);
                if let Some(cwd_fd) = cwd_fd_opt
                    && let Ok(cwd_desc) = file_description(cwd_fd, token)
                {
                    return Ok(cwd_desc);
                }
            } else {
                let fh = usize::try_from(start_dirfd).map_err(|_| LinuxErrno::EBADF)?;
                return file_description(FileHandle::from(fh), token).map_err(map_err);
            }
        }
        return open_linux_description(
            start_dirfd,
            raw_dir,
            REDOX_O_STAT | REDOX_O_DIRECTORY,
            0,
            token,
        );
    }

    let (_, cwd_fd_opt, cached_cwd, root_prefix, _) = current_ns_cwd(token);
    let mut cur_desc = if raw_dir.starts_with('/') {
        open_linux_description(AT_FDCWD, "/", REDOX_O_STAT | REDOX_O_DIRECTORY, 0, token)?
    } else if start_dirfd == AT_FDCWD {
        if let Some(cwd_fd) = cwd_fd_opt
            && let Ok(cwd_desc) = file_description(cwd_fd, token)
        {
            cwd_desc
        } else {
            open_linux_description(
                AT_FDCWD,
                &cached_cwd,
                REDOX_O_STAT | REDOX_O_DIRECTORY,
                0,
                token,
            )?
        }
    } else {
        let fh = usize::try_from(start_dirfd).map_err(|_| LinuxErrno::EBADF)?;
        file_description(FileHandle::from(fh), token).map_err(map_err)?
    };

    for comp in raw_dir.split('/') {
        if comp.is_empty() || comp == "." {
            continue;
        }
        let cur_linux = match raw_fpath_of(&cur_desc, token) {
            Ok(s) => fpath_to_linux_in_root(&s, &root_prefix),
            Err(err) => {
                release_description(cur_desc, token);
                return Err(err);
            }
        };
        let next_abs = if comp == ".." {
            match cur_linux.rsplit_once('/') {
                Some(("", _)) | None => String::from("/"),
                Some((p, _)) => String::from(p),
            }
        } else if cur_linux == "/" {
            format!("/{comp}")
        } else {
            format!("{cur_linux}/{comp}")
        };
        release_description(cur_desc, token);
        cur_desc = open_linux_description(
            AT_FDCWD,
            &next_abs,
            REDOX_O_STAT | REDOX_O_DIRECTORY,
            0,
            token,
        )?;
        let st = match stat_from_description(&cur_desc, token) {
            Ok(s) => s,
            Err(err) => {
                release_description(cur_desc, token);
                return Err(err);
            }
        };
        if (st.st_mode & MODE_TYPE) != MODE_DIR {
            release_description(cur_desc, token);
            return Err(LinuxErrno::ENOTDIR);
        }
    }

    Ok(cur_desc)
}

/// Resolves and opens `(dirfd, raw_path)` with the given Redox open flags,
/// following cross-scheme symlinks up to `SYMLOOP_MAX`.
pub(super) fn open_linux_description(
    dirfd_raw: i32,
    raw_path: &str,
    redox_flags: usize,
    redox_fcntl_flags: u32,
    token: &mut CleanLockToken,
) -> LinuxResult<Arc<LockedFileDescription>> {
    if raw_path.is_empty() {
        return Err(LinuxErrno::ENOENT);
    }

    let (ns_fd_opt, cwd_fd_opt, cached_cwd, root_prefix, _umask) = current_ns_cwd(token);
    let has_dotdot = has_parent_component(raw_path);
    let must_be_dir = requires_directory(raw_path);
    let eff_flags = if must_be_dir && (redox_flags & REDOX_O_SYMLINK) == 0 {
        redox_flags | REDOX_O_DIRECTORY
    } else {
        redox_flags
    };

    // If the path contains `..` segments, walk the parent directory in real
    // filesystem order before opening the final component so symlink+`..` and
    // missing intermediate directories are never collapsed lexically.
    if has_dotdot && split_explicit_scheme(raw_path).is_none() {
        let trimmed = raw_path.trim_end_matches('/');
        if trimmed.is_empty() {
            return open_absolute_with_ctx(
                ns_fd_opt,
                &root_prefix,
                "/",
                eff_flags,
                redox_fcntl_flags,
                token,
            );
        }
        let (parent_raw, leaf) = match trimmed.rsplit_once('/') {
            Some(("", name)) => ("/", name),
            Some((p, name)) => (p, name),
            None => (".", trimmed),
        };
        if leaf == "." || leaf == ".." {
            let dir_desc = resolve_dir_components(dirfd_raw, trimmed, token)?;
            let dir_linux = match raw_fpath_of(&dir_desc, token) {
                Ok(s) => fpath_to_linux_in_root(&s, &root_prefix),
                Err(err) => {
                    release_description(dir_desc, token);
                    return Err(err);
                }
            };
            release_description(dir_desc, token);
            return open_absolute_with_ctx(
                ns_fd_opt,
                &root_prefix,
                &dir_linux,
                eff_flags,
                redox_fcntl_flags,
                token,
            );
        }
        let parent_desc = resolve_dir_components(dirfd_raw, parent_raw, token)?;
        let parent_linux = match raw_fpath_of(&parent_desc, token) {
            Ok(s) => fpath_to_linux_in_root(&s, &root_prefix),
            Err(err) => {
                release_description(parent_desc, token);
                return Err(err);
            }
        };
        release_description(parent_desc, token);
        let target_abs = if parent_linux == "/" {
            format!("/{leaf}")
        } else {
            format!("{parent_linux}/{leaf}")
        };
        return open_absolute_with_ctx(
            ns_fd_opt,
            &root_prefix,
            &target_abs,
            eff_flags,
            redox_fcntl_flags,
            token,
        );
    }

    // Relative path with an explicit dirfd (not AT_FDCWD): attempt directly on
    // dirfd first; fall back to scheme-root resolution on EXDEV (cross-scheme
    // symlink) or EACCES/ENOSYS/EOPNOTSUPP (e.g. ramfs only permits openat on
    // its root inode).
    if !raw_path.starts_with('/') && dirfd_raw != AT_FDCWD {
        let dir_fh = usize::try_from(dirfd_raw).map_err(|_| LinuxErrno::EBADF)?;
        let base_desc = file_description(FileHandle::from(dir_fh), token).map_err(map_err)?;
        let res = open_on_desc(&base_desc, raw_path, eff_flags, redox_fcntl_flags, token);
        match res {
            Ok(desc) => {
                release_description(base_desc, token);
                return Ok(desc);
            }
            Err(err) if err.errno == EXDEV => {
                let target = resolve_exdev_target(&base_desc, raw_path, token);
                release_description(base_desc, token);
                let next_path = target?;
                return open_absolute_resolved(&next_path, eff_flags, redox_fcntl_flags, token);
            }
            Err(err) if matches!(err.errno, EACCES | ENOSYS | EOPNOTSUPP) => {
                let base_str_res = raw_fpath_of(&base_desc, token);
                release_description(base_desc, token);
                let base_str = base_str_res?;
                let base_linux = fpath_to_linux_in_root(&base_str, &root_prefix);
                let abs = normalize_posix_path(&base_linux, raw_path);
                return open_absolute_with_ctx(
                    ns_fd_opt,
                    &root_prefix,
                    &abs,
                    eff_flags,
                    redox_fcntl_flags,
                    token,
                );
            }
            Err(err) => {
                release_description(base_desc, token);
                return Err(map_err(err));
            }
        }
    }

    // Relative path with AT_FDCWD: try cwd_fd directly if present, falling back
    // to scheme-root resolution using the LIVE `cwd_fd` path when the scheme
    // restricts openat to its root inode (such as ramfs).
    if !raw_path.starts_with('/') {
        if let Some(cwd_fd) = cwd_fd_opt
            && let Ok(cwd_desc) = file_description(cwd_fd, token)
        {
            let res = open_on_desc(&cwd_desc, raw_path, eff_flags, redox_fcntl_flags, token);
            match res {
                Ok(desc) => {
                    release_description(cwd_desc, token);
                    return Ok(desc);
                }
                Err(err) if err.errno == EXDEV => {
                    let target = resolve_exdev_target(&cwd_desc, raw_path, token);
                    release_description(cwd_desc, token);
                    let next_path = target?;
                    return open_absolute_resolved(&next_path, eff_flags, redox_fcntl_flags, token);
                }
                Err(err) if matches!(err.errno, EACCES | ENOSYS | EOPNOTSUPP) => {
                    let live_res = raw_fpath_of(&cwd_desc, token)
                        .map(|s| fpath_to_linux_in_root(&s, &root_prefix));
                    release_description(cwd_desc, token);
                    let base = live_res?;
                    let abs = normalize_posix_path(&base, raw_path);
                    return open_absolute_with_ctx(
                        ns_fd_opt,
                        &root_prefix,
                        &abs,
                        eff_flags,
                        redox_fcntl_flags,
                        token,
                    );
                }
                Err(err) => {
                    release_description(cwd_desc, token);
                    return Err(map_err(err));
                }
            }
        }
        let abs = normalize_posix_path(&cached_cwd, raw_path);
        return open_absolute_with_ctx(
            ns_fd_opt,
            &root_prefix,
            &abs,
            eff_flags,
            redox_fcntl_flags,
            token,
        );
    }

    // Absolute path (or explicit `/scheme/...` target).
    if split_explicit_scheme(raw_path).is_some() {
        return open_absolute_with_ctx(
            ns_fd_opt,
            &root_prefix,
            raw_path,
            eff_flags,
            redox_fcntl_flags,
            token,
        );
    }
    let abs = normalize_posix_path("/", raw_path);
    open_absolute_with_ctx(
        ns_fd_opt,
        &root_prefix,
        &abs,
        eff_flags,
        redox_fcntl_flags,
        token,
    )
}

fn open_absolute_resolved(
    path: &str,
    redox_flags: usize,
    redox_fcntl_flags: u32,
    token: &mut CleanLockToken,
) -> LinuxResult<Arc<LockedFileDescription>> {
    let (ns_fd_opt, _, cwd_path, root_prefix, _) = current_ns_cwd(token);
    let resolved = if split_explicit_scheme(path).is_some() {
        String::from(path)
    } else {
        normalize_posix_path(&cwd_path, path)
    };
    open_absolute_with_ctx(
        ns_fd_opt,
        &root_prefix,
        &resolved,
        redox_flags,
        redox_fcntl_flags,
        token,
    )
}

fn open_absolute_with_ctx(
    ns_fd_opt: Option<FileHandle>,
    root_prefix: &str,
    initial_path: &str,
    redox_flags: usize,
    redox_fcntl_flags: u32,
    token: &mut CleanLockToken,
) -> LinuxResult<Arc<LockedFileDescription>> {
    let ns_fd = ns_fd_opt.ok_or(LinuxErrno::ENOENT)?;
    let (own_pid, own_tid) = {
        let cur = context::current();
        let g = cur.read(token.token());
        let tid = if g.linux.tid != 0 { g.linux.tid } else { g.pid };
        (g.pid, tid)
    };
    let mut cur_path = if initial_path == "/proc/thread-self"
        && (redox_flags & (REDOX_O_SYMLINK | REDOX_O_NOFOLLOW)) == 0
    {
        format!("/proc/{own_pid}/task/{own_tid}")
    } else if let Some(rest) = initial_path.strip_prefix("/proc/thread-self/") {
        format!("/proc/{own_pid}/task/{own_tid}/{rest}")
    } else {
        String::from(initial_path)
    };

    for _ in 0..SYMLOOP_MAX {
        let (scheme_name, rel_path, fallback_file_rel) =
            route_abs_to_scheme(&cur_path, root_prefix);

        let root_res = open_scheme_root(ns_fd, &scheme_name, token);
        let (root_desc, open_rel) = match root_res {
            Ok(root) => (root, rel_path),
            Err(_) => {
                let Some(fb_rel) = fallback_file_rel else {
                    return Err(LinuxErrno::ENOENT);
                };
                let file_root = open_scheme_root(ns_fd, "file", token)?;
                (file_root, fb_rel)
            }
        };

        let open_res = open_on_desc(&root_desc, &open_rel, redox_flags, redox_fcntl_flags, token);
        match open_res {
            Ok(desc) => {
                release_description(root_desc, token);
                return Ok(desc);
            }
            Err(err) if err.errno == EXDEV => {
                let next_target = resolve_exdev_target(&root_desc, &open_rel, token);
                release_description(root_desc, token);
                let target = next_target?;
                cur_path = if split_explicit_scheme(&target).is_some() || target.starts_with('/') {
                    target
                } else {
                    let parent = match cur_path.rsplit_once('/') {
                        Some(("", _)) | None => "/",
                        Some((p, _)) => p,
                    };
                    normalize_posix_path(parent, &target)
                };
            }
            Err(err) => {
                release_description(root_desc, token);
                return Err(map_err(err));
            }
        }
    }
    Err(LinuxErrno::ELOOP)
}

/// Reopens an existing file description (for `/proc/self/fd/<n>` and
/// `/dev/{fd/<n>,stdin,stdout,stderr}`), producing a fresh `FileDescription`
/// with an independent cursor and the caller's requested open flags while
/// preserving inode identity.
fn reopen_existing_description(
    existing: Arc<LockedFileDescription>,
    flags_u32: u32,
    redox_flags: usize,
    redox_fcntl_flags: u32,
    token: &mut CleanLockToken,
) -> LinuxResult<Arc<LockedFileDescription>> {
    let (scheme_ref, num, dflags, internal_flags) = {
        let d = existing.read(token.token());
        (
            d.scheme_ref.clone(),
            d.number,
            d.flags as usize,
            d.internal_flags,
        )
    };

    // Kernel pipe: allocate a fresh FileDescription with only the newly
    // requested status flags (so `O_NONBLOCK` is never inherited from the
    // original description) and increment the pipe endpoint refcount.
    if matches!(
        scheme_ref,
        crate::context::file::KernelSchemeRef::Global(syscall::data::GlobalSchemes::Pipe)
    ) {
        if (redox_flags & REDOX_O_DIRECTORY) != 0 {
            release_description(existing, token);
            return Err(LinuxErrno::ENOTDIR);
        }
        let acc_ok = if (flags_u32 & O_PATH) != 0 {
            true
        } else {
            let req_acc = flags_u32 & O_ACCMODE;
            let is_writer = (num & 1) != 0;
            let want_read = req_acc != O_WRONLY;
            let want_write = req_acc != O_RDONLY;
            (!want_read || !is_writer) && (!want_write || is_writer)
        };
        if !acc_ok {
            release_description(existing, token);
            return Err(LinuxErrno::EACCES);
        }
        let new_num = match crate::scheme::pipe::reopen_end(num, token) {
            Ok(id) => id,
            Err(err) => {
                release_description(existing, token);
                return Err(map_err(err));
            }
        };
        release_description(existing, token);
        return Ok(Arc::new(RwLock::new(FileDescription {
            offset: 0,
            internal_flags,
            scheme_ref,
            number: new_num,
            flags: redox_flags as u32,
        })));
    }

    // Try inode-preserving empty-path reopen (`RedoxFS`, `ramfs`, `devfs`).
    // Mirror Linux's plain-`O_RDONLY` directory-open rule when `ramfs` returns
    // `EISDIR` without `O_DIRECTORY`.
    let reopen_res = match open_on_desc(&existing, "", redox_flags, redox_fcntl_flags, token) {
        Err(err)
            if err.errno == syscall::error::EISDIR
                && (flags_u32 & O_ACCMODE) == O_RDONLY
                && (flags_u32 & (O_CREAT | O_TRUNC | O_PATH)) == 0
                && (redox_flags & REDOX_O_DIRECTORY) == 0 =>
        {
            open_on_desc(
                &existing,
                "",
                redox_flags | REDOX_O_DIRECTORY,
                redox_fcntl_flags,
                token,
            )
        }
        other => other,
    };
    match reopen_res {
        Ok(fresh) => {
            release_description(existing, token);
            return Ok(fresh);
        }
        Err(err)
            if matches!(
                err.errno,
                syscall::error::EACCES
                    | syscall::error::EPERM
                    | syscall::error::ENOTDIR
                    | syscall::error::EISDIR
                    | syscall::error::EROFS
                    | syscall::error::EBUSY
            ) =>
        {
            release_description(existing, token);
            return Err(map_err(err));
        }
        Err(_) => {}
    }

    // Fallback for non-seekable character/device/socket schemes that do not
    // implement empty-path reopen. Never silently share a regular-file cursor.
    let st = stat_from_description(&existing, token).ok();
    if st
        .as_ref()
        .is_some_and(|s| (s.st_mode & MODE_TYPE) == syscall::flag::MODE_FILE)
    {
        release_description(existing, token);
        return Err(LinuxErrno::EOPNOTSUPP);
    }
    let acc_ok = if (flags_u32 & O_PATH) != 0 {
        true
    } else {
        let req_acc = flags_u32 & O_ACCMODE;
        let have_acc = dflags & REDOX_O_ACCMODE;
        let want_read = req_acc != O_WRONLY;
        let want_write = req_acc != O_RDONLY;
        let have_read = have_acc != REDOX_O_WRONLY;
        let have_write = have_acc != REDOX_O_RDONLY;
        (!want_read || have_read) && (!want_write || have_write)
    };
    if !acc_ok {
        release_description(existing, token);
        return Err(LinuxErrno::EACCES);
    }
    if (redox_flags & REDOX_O_DIRECTORY) != 0 {
        let is_dir = st
            .as_ref()
            .is_some_and(|s| (s.st_mode & MODE_TYPE) == MODE_DIR);
        if !is_dir {
            release_description(existing, token);
            return Err(LinuxErrno::ENOTDIR);
        }
    }
    Ok(existing)
}

/// Linux `openat(2)` (and `open(2)` on `x86_64` with `AT_FDCWD`).
pub(super) fn linux_openat(
    arch: Arch,
    dirfd_raw: i32,
    path_ptr: usize,
    flags_raw: usize,
    mode_raw: usize,
    token: &mut CleanLockToken,
) -> LinuxResult {
    let path = read_user_cstr(path_ptr)?;
    let umask = context::current().read(token.token()).linux.umask;
    let flags_u32 = flags_raw as u32;
    let tr = linux_open_flags_to_redox(arch, flags_u32, mode_raw as u32, umask);

    // On Linux, `open("foo/", O_CREAT, ...)` must fail (`EISDIR`) rather than
    // forwarding `O_CREAT | O_DIRECTORY` (which Redox schemes interpret as
    // `mkdir`). Likewise, any write/create/truncate open on a path ending in
    // `/` or `/.` must validate that the target is a directory BEFORE mutating
    // the filesystem (so `open("/tmp/file/.", O_WRONLY|O_TRUNC)` returns
    // `ENOTDIR` without truncating `file`). `O_PATH` already clears creation
    // and truncation bits in `tr.redox_flags`.
    if requires_directory(&path) {
        if path.ends_with('/') && (tr.redox_flags & REDOX_O_CREAT) != 0 {
            return Err(LinuxErrno::EISDIR);
        }
        let mutating_or_write = (tr.redox_flags & (REDOX_O_CREAT | syscall::flag::O_TRUNC)) != 0
            || ((flags_u32 & O_PATH) == 0 && (flags_u32 & O_ACCMODE) != O_RDONLY);
        if mutating_or_write {
            let probe_path = strip_trailing_dir_markers(&path);
            let probe = open_linux_description(dirfd_raw, probe_path, REDOX_O_STAT, 0, token)?;
            let st = stat_from_description(&probe, token);
            release_description(probe, token);
            let st = st?;
            return if (st.st_mode & MODE_TYPE) == MODE_DIR {
                Err(LinuxErrno::EISDIR)
            } else {
                Err(LinuxErrno::ENOTDIR)
            };
        }
    }

    // Reserve a lower descriptor slot BEFORE invoking the backing scheme so
    // `O_CREAT` / `O_TRUNC` can never mutate the filesystem when the table is
    // already full (`EMFILE`).
    let reserved = {
        let current_lock = context::current();
        let mut current = current_lock.read(token.token());
        let (context, mut subtoken) = current.token_split();
        let mut files = context.files.write(subtoken.token());
        files.reserve_lower_slot(0).map_err(map_err)?
    };

    // Fast path for opening process-self file descriptor aliases
    // (`/proc/self/fd/<n>`, `/proc/<own_pid>/fd/<n>`, `/dev/fd/<n>`,
    // `/dev/stdin`, `/dev/stdout`, `/dev/stderr`). Creates a fresh open file
    // description with independent cursor and requested flags whenever the
    // underlying scheme supports inode-preserving reopen (`RedoxFS`, `ramfs`,
    // `devfs`, `pipe`), without relying on a potentially replaced pathname.
    let mut desc_res = None;
    if (flags_u32 & (O_CREAT | O_EXCL)) == 0
        && (tr.redox_flags & (REDOX_O_NOFOLLOW | REDOX_O_SYMLINK)) == 0
        && (dirfd_raw == AT_FDCWD || path.starts_with('/'))
    {
        let (own_pid, cached_cwd) = {
            let cur_lock = context::current();
            let g = cur_lock.read(token.token());
            (g.pid, g.linux.cwd_path.clone())
        };
        let norm_abs = if path.starts_with('/') {
            normalize_posix_path("/", &path)
        } else {
            normalize_posix_path(&cached_cwd, &path)
        };
        if let Some(target_fd) = parse_own_fd_alias(&norm_abs, own_pid) {
            desc_res = Some(match super::lower_fd(target_fd) {
                Ok(fh) => match file_description(fh, token) {
                    Ok(existing) => reopen_existing_description(
                        existing,
                        flags_u32,
                        tr.redox_flags,
                        tr.redox_fcntl_flags,
                        token,
                    ),
                    Err(_) => Err(LinuxErrno::ENOENT),
                },
                Err(_) => Err(LinuxErrno::ENOENT),
            });
        }
    }

    let mut desc_res = match desc_res {
        Some(res) => res,
        None => open_linux_description(
            dirfd_raw,
            &path,
            tr.redox_flags,
            tr.redox_fcntl_flags,
            token,
        ),
    };
    // Linux allows opening directories with plain `O_RDONLY` (without
    // `O_DIRECTORY`), whereas Redox schemes such as `ramfs` return `EISDIR`
    // unless `O_DIRECTORY` is set. Retry once with `O_DIRECTORY` for pure
    // read-only opens.
    if matches!(desc_res, Err(LinuxErrno::EISDIR))
        && (flags_u32 & O_ACCMODE) == O_RDONLY
        && (flags_u32 & (O_CREAT | O_TRUNC | O_PATH)) == 0
        && (tr.redox_flags & REDOX_O_DIRECTORY) == 0
    {
        desc_res = open_linux_description(
            dirfd_raw,
            &path,
            tr.redox_flags | REDOX_O_DIRECTORY,
            tr.redox_fcntl_flags,
            token,
        );
    }

    let desc = match desc_res {
        Ok(d) => d,
        Err(err) => {
            let current_lock = context::current();
            let mut current = current_lock.read(token.token());
            let (context, mut subtoken) = current.token_split();
            context
                .files
                .write(subtoken.token())
                .cancel_reserved_lower_slot(reserved);
            return Err(err);
        }
    };

    // If `O_PATH` was combined with a trailing `/` or `/.` on a non-directory,
    // verify directory type before exposing the fd.
    if requires_directory(&path) && (flags_u32 & O_PATH) != 0 {
        let is_dir = stat_from_description(&desc, token)
            .map(|st| (st.st_mode & MODE_TYPE) == MODE_DIR)
            .unwrap_or(false);
        if !is_dir {
            release_description(desc, token);
            let current_lock = context::current();
            let mut current = current_lock.read(token.token());
            let (context, mut subtoken) = current.token_split();
            context
                .files
                .write(subtoken.token())
                .cancel_reserved_lower_slot(reserved);
            return Err(LinuxErrno::ENOTDIR);
        }
    }

    let fd_obj = FileDescriptor { description: desc };
    let commit = {
        let current_lock = context::current();
        let mut current = current_lock.read(token.token());
        let (context, mut subtoken) = current.token_split();
        let mut files = context.files.write(subtoken.token());
        files.commit_reserved_lower_slot(reserved, fd_obj, tr.cloexec)
    };
    match commit {
        Ok(handle) => Ok(handle.into()),
        Err((err, uninserted)) => {
            let _ = uninserted.close(token);
            Err(map_err(err))
        }
    }
}

pub(super) fn kstat_from_description(
    desc: &Arc<LockedFileDescription>,
    token: &mut CleanLockToken,
) -> LinuxResult<crate::scheme::KernelStat> {
    let (scheme, number) = {
        let d = desc.read(token.token());
        (d.scheme_ref.upgrade().map_err(map_err)?, d.number)
    };
    scheme.fstat_kernel(number, token).map_err(map_err)
}

pub(super) fn stat_from_description(
    desc: &Arc<LockedFileDescription>,
    token: &mut CleanLockToken,
) -> LinuxResult<Stat> {
    kstat_from_description(desc, token).map(|k| k.stat)
}

fn write_linux_stat(
    arch: Arch,
    kstat: &crate::scheme::KernelStat,
    statbuf_ptr: usize,
) -> LinuxResult {
    let st = &kstat.stat;
    let blksize = if st.st_blksize == 0 {
        4096
    } else {
        st.st_blksize
    };
    let rdev = kstat.rdev;
    match arch {
        Arch::X86_64 => {
            let linux_st = x86_64::Stat {
                st_dev: st.st_dev,
                st_ino: st.st_ino,
                st_nlink: u64::from(st.st_nlink.max(1)),
                st_mode: u32::from(st.st_mode),
                st_uid: st.st_uid,
                st_gid: st.st_gid,
                _pad0: 0,
                st_rdev: rdev,
                st_size: st.st_size as i64,
                st_blksize: i64::from(blksize),
                st_blocks: st.st_blocks as i64,
                st_atime: st.st_atime as i64,
                st_atime_nsec: i64::from(st.st_atime_nsec),
                st_mtime: st.st_mtime as i64,
                st_mtime_nsec: i64::from(st.st_mtime_nsec),
                st_ctime: st.st_ctime as i64,
                st_ctime_nsec: i64::from(st.st_ctime_nsec),
                _unused: [0; 3],
            };
            let bytes = linux_st.to_bytes();
            let dst = UserSlice::wo(statbuf_ptr, bytes.len()).map_err(map_err)?;
            dst.copy_from_slice(&bytes).map_err(map_err)?;
        }
        Arch::Aarch64 => {
            let linux_st = aarch64::Stat {
                st_dev: st.st_dev,
                st_ino: st.st_ino,
                st_mode: u32::from(st.st_mode),
                st_nlink: st.st_nlink.max(1),
                st_uid: st.st_uid,
                st_gid: st.st_gid,
                st_rdev: rdev,
                _pad1: 0,
                st_size: st.st_size as i64,
                st_blksize: blksize as i32,
                _pad2: 0,
                st_blocks: st.st_blocks as i64,
                st_atime: st.st_atime as i64,
                st_atime_nsec: i64::from(st.st_atime_nsec),
                st_mtime: st.st_mtime as i64,
                st_mtime_nsec: i64::from(st.st_mtime_nsec),
                st_ctime: st.st_ctime as i64,
                st_ctime_nsec: i64::from(st.st_ctime_nsec),
                _unused: [0; 2],
            };
            let bytes = linux_st.to_bytes();
            let dst = UserSlice::wo(statbuf_ptr, bytes.len()).map_err(map_err)?;
            dst.copy_from_slice(&bytes).map_err(map_err)?;
        }
    }
    Ok(0)
}

/// Linux `fstat(2)`.
pub(super) fn linux_fstat(
    arch: Arch,
    fd: FileHandle,
    statbuf_ptr: usize,
    token: &mut CleanLockToken,
) -> LinuxResult {
    let desc = file_description(fd, token).map_err(map_err)?;
    let res = kstat_from_description(&desc, token)
        .and_then(|st| write_linux_stat(arch, &st, statbuf_ptr));
    release_description(desc, token);
    res
}

fn stat_at_raw(
    dirfd_raw: i32,
    path_ptr: usize,
    flags: u32,
    token: &mut CleanLockToken,
) -> LinuxResult<crate::scheme::KernelStat> {
    let path = read_user_cstr(path_ptr)?;
    if path.is_empty() {
        if flags & AT_EMPTY_PATH == 0 {
            return Err(LinuxErrno::ENOENT);
        }
        let desc = open_empty_path_target(dirfd_raw, token)?;
        let res = kstat_from_description(&desc, token);
        release_description(desc, token);
        return res;
    }

    let mut open_flags = REDOX_O_STAT;
    if flags & AT_SYMLINK_NOFOLLOW != 0 {
        open_flags |= REDOX_O_NOFOLLOW;
    }
    let desc = open_linux_description(dirfd_raw, &path, open_flags, 0, token)?;
    let res = kstat_from_description(&desc, token);
    release_description(desc, token);
    res
}

/// Linux `newfstatat(2)` (and `stat(2)` / `lstat(2)` on `x86_64`).
pub(super) fn linux_newfstatat(
    arch: Arch,
    dirfd_raw: i32,
    path_ptr: usize,
    statbuf_ptr: usize,
    flags: u32,
    token: &mut CleanLockToken,
) -> LinuxResult {
    let allowed = AT_SYMLINK_NOFOLLOW | AT_EMPTY_PATH;
    if flags & !allowed != 0 {
        return Err(LinuxErrno::EINVAL);
    }
    let kstat = stat_at_raw(dirfd_raw, path_ptr, flags, token)?;
    write_linux_stat(arch, &kstat, statbuf_ptr)
}

/// Linux `statx(2)`.
pub(super) fn linux_statx(
    dirfd_raw: i32,
    path_ptr: usize,
    flags: u32,
    _mask: u32,
    statxbuf_ptr: usize,
    token: &mut CleanLockToken,
) -> LinuxResult {
    // Allow AT_SYMLINK_NOFOLLOW, AT_EMPTY_PATH, and sync flags (bits 0x2000..0x4000).
    let allowed = AT_SYMLINK_NOFOLLOW | AT_EMPTY_PATH | 0x6000;
    if flags & !allowed != 0 {
        return Err(LinuxErrno::EINVAL);
    }
    let kstat = stat_at_raw(
        dirfd_raw,
        path_ptr,
        flags & (AT_SYMLINK_NOFOLLOW | AT_EMPTY_PATH),
        token,
    )?;
    let st = &kstat.stat;
    let blksize = if st.st_blksize == 0 {
        4096
    } else {
        st.st_blksize
    };
    let stx = Statx {
        stx_mask: STATX_BASIC_STATS,
        stx_blksize: blksize,
        stx_attributes: 0,
        stx_nlink: st.st_nlink.max(1),
        stx_uid: st.st_uid,
        stx_gid: st.st_gid,
        stx_mode: st.st_mode,
        _spare0: [0],
        stx_ino: st.st_ino,
        stx_size: st.st_size,
        stx_blocks: st.st_blocks,
        stx_attributes_mask: 0,
        stx_atime: StatxTimestamp {
            tv_sec: st.st_atime as i64,
            tv_nsec: st.st_atime_nsec,
            _reserved: 0,
        },
        stx_btime: StatxTimestamp::default(),
        stx_ctime: StatxTimestamp {
            tv_sec: st.st_ctime as i64,
            tv_nsec: st.st_ctime_nsec,
            _reserved: 0,
        },
        stx_mtime: StatxTimestamp {
            tv_sec: st.st_mtime as i64,
            tv_nsec: st.st_mtime_nsec,
            _reserved: 0,
        },
        stx_rdev_major: (kstat.rdev >> 8) as u32,
        stx_rdev_minor: (kstat.rdev & 0xff) as u32,
        stx_dev_major: (st.st_dev >> 8) as u32,
        stx_dev_minor: (st.st_dev & 0xff) as u32,
        stx_mnt_id: 0,
        stx_dio_mem_align: 0,
        stx_dio_offset_align: 0,
        _spare3: [0; 12],
    };
    let bytes = stx.to_bytes();
    let dst = UserSlice::wo(statxbuf_ptr, bytes.len()).map_err(map_err)?;
    dst.copy_from_slice(&bytes).map_err(map_err)?;
    Ok(0)
}

/// Linux `faccessat(2)` / `faccessat2(2)` (and `access(2)` on `x86_64`).
pub(super) fn linux_faccessat(
    dirfd_raw: i32,
    path_ptr: usize,
    mode: u32,
    flags: u32,
    token: &mut CleanLockToken,
) -> LinuxResult {
    let allowed = AT_EACCESS | AT_SYMLINK_NOFOLLOW;
    if flags & !allowed != 0 || mode & !(F_OK | R_OK | W_OK | X_OK) != 0 {
        return Err(LinuxErrno::EINVAL);
    }
    let st = stat_at_raw(dirfd_raw, path_ptr, flags & AT_SYMLINK_NOFOLLOW, token)?.stat;
    if mode == F_OK {
        return Ok(0);
    }
    let (uid, gid) = {
        let ctx_lock = context::current();
        let guard = ctx_lock.read(token.token());
        (guard.euid, guard.egid)
    };
    if uid == 0 {
        // Root has read/write access on everything, and execute if any exec bit is set.
        if mode & X_OK != 0 && (st.st_mode & 0o111) == 0 && (st.st_mode & MODE_TYPE) != MODE_DIR {
            return Err(LinuxErrno::EACCES);
        }
        return Ok(0);
    }
    let perm_shift = if uid == st.st_uid {
        6
    } else if gid == st.st_gid {
        3
    } else {
        0
    };
    let bits = (u32::from(st.st_mode & MODE_PERM) >> perm_shift) & 0o7;
    if (mode & R_OK != 0 && bits & 4 == 0)
        || (mode & W_OK != 0 && bits & 2 == 0)
        || (mode & X_OK != 0 && bits & 1 == 0)
    {
        return Err(LinuxErrno::EACCES);
    }
    Ok(0)
}

/// Linux `getcwd(2)`. Returns the number of bytes written including the
/// trailing NUL byte (matching the Linux kernel syscall ABI).
pub(super) fn linux_getcwd(buf_ptr: usize, size: usize, token: &mut CleanLockToken) -> LinuxResult {
    if size == 0 {
        return Err(LinuxErrno::EINVAL);
    }
    let (_, cwd_fd_opt, cached_cwd, root_prefix, _) = current_ns_cwd(token);
    let cwd = live_cwd_path(cwd_fd_opt, &cached_cwd, &root_prefix, token)?;
    let needed = cwd.len().checked_add(1).ok_or(LinuxErrno::ENAMETOOLONG)?;
    if size < needed {
        return Err(LinuxErrno::ERANGE);
    }
    let dst = UserSlice::wo(buf_ptr, needed).map_err(map_err)?;
    let mut bytes = vec::Vec::with_capacity(needed);
    bytes.extend_from_slice(cwd.as_bytes());
    bytes.push(0);
    dst.copy_from_slice(&bytes).map_err(map_err)?;
    Ok(needed)
}

fn replace_cwd_upper_fd(
    new_desc: Arc<LockedFileDescription>,
    new_cwd_path: String,
    token: &mut CleanLockToken,
) -> LinuxResult {
    let old_cwd_fd = context::current().read(token.token()).linux.cwd_fd;
    let new_fd_obj = FileDescriptor {
        description: new_desc,
    };

    let (installed_handle, old_desc_to_close) = {
        let current_lock = context::current();
        let mut current = current_lock.read(token.token());
        let (context, mut subtoken) = current.token_split();
        let mut files = context.files.write(subtoken.token());
        if let Some(existing_fh) = old_cwd_fd {
            match files.replace_upper_file(existing_fh, new_fd_obj) {
                Ok(old) => (Ok(existing_fh), old),
                Err((err, uninserted)) => (Err((err, uninserted)), None),
            }
        } else {
            match files.insert_upper_file(new_fd_obj) {
                Ok(fh) => (Ok(fh), None),
                Err((err, uninserted)) => (Err((err, uninserted)), None),
            }
        }
    };

    if let Some(old_fd) = old_desc_to_close {
        let _ = old_fd.close(token);
    }

    match installed_handle {
        Ok(fh) => {
            let ctx_lock = context::current();
            let mut guard = ctx_lock.write(token.token());
            guard.linux.cwd_fd = Some(fh);
            guard.linux.cwd_path = new_cwd_path;
            Ok(0)
        }
        Err((err, uninserted)) => {
            let _ = uninserted.close(token);
            Err(map_err(err))
        }
    }
}

/// Linux `chdir(2)`.
pub(super) fn linux_chdir(path_ptr: usize, token: &mut CleanLockToken) -> LinuxResult {
    let path = read_user_cstr(path_ptr)?;
    let desc = open_linux_description(AT_FDCWD, &path, REDOX_O_STAT | REDOX_O_DIRECTORY, 0, token)?;
    let st = match stat_from_description(&desc, token) {
        Ok(s) => s,
        Err(err) => {
            release_description(desc, token);
            return Err(err);
        }
    };
    if (st.st_mode & MODE_TYPE) != MODE_DIR {
        release_description(desc, token);
        return Err(LinuxErrno::ENOTDIR);
    }
    let (_, cwd_fd_opt, cached_cwd, root_prefix, _) = current_ns_cwd(token);
    let new_cwd = raw_fpath_of(&desc, token)
        .map(|s| fpath_to_linux_in_root(&s, &root_prefix))
        .unwrap_or_else(|_| {
            let old_cwd =
                live_cwd_path(cwd_fd_opt, &cached_cwd, &root_prefix, token).unwrap_or(cached_cwd);
            normalize_posix_path(&old_cwd, &path)
        });
    replace_cwd_upper_fd(desc, new_cwd, token)
}

/// Linux `fchdir(2)`.
pub(super) fn linux_fchdir(fd: FileHandle, token: &mut CleanLockToken) -> LinuxResult {
    let desc = file_description(fd, token).map_err(map_err)?;
    let st = match stat_from_description(&desc, token) {
        Ok(s) => s,
        Err(err) => {
            release_description(desc, token);
            return Err(err);
        }
    };
    if (st.st_mode & MODE_TYPE) != MODE_DIR {
        release_description(desc, token);
        return Err(LinuxErrno::ENOTDIR);
    }
    let root_prefix = context::current()
        .read(token.token())
        .linux
        .root_prefix
        .clone();
    let new_cwd = raw_fpath_of(&desc, token)
        .map(|s| fpath_to_linux_in_root(&s, &root_prefix))
        .unwrap_or_else(|_| String::from("/"));

    // Clone the description reference for the upper cwd_fd slot and release
    // our temporary reference.
    let cloned = Arc::clone(&desc);
    release_description(desc, token);
    replace_cwd_upper_fd(cloned, new_cwd, token)
}

/// Linux `getdents64(2)`.
pub(super) fn linux_getdents64(
    fd: FileHandle,
    dirp: usize,
    count: usize,
    token: &mut CleanLockToken,
) -> LinuxResult {
    if count == 0 {
        return Err(LinuxErrno::EINVAL);
    }
    let dst_slice = UserSlice::wo(dirp, count).map_err(map_err)?;
    let desc = file_description(fd, token).map_err(map_err)?;
    let (scheme, number, start_opaque) = {
        let d = desc.read(token.token());
        let dflags = d.flags as usize;
        // Linux rejects `O_PATH` (`O_STAT`) and write-only handles with `EBADF`.
        if dflags & REDOX_O_STAT != 0 || (dflags & REDOX_O_ACCMODE) == REDOX_O_WRONLY {
            drop(d);
            release_description(desc, token);
            return Err(LinuxErrno::EBADF);
        }
        match d.scheme_ref.upgrade() {
            Ok(s) => (s, d.number, d.offset),
            Err(err) => {
                drop(d);
                release_description(desc, token);
                return Err(map_err(err));
            }
        }
    };

    let mut kbuf = vec![0u8; PAGE_SIZE];
    let n = match scheme.getdents_kernel(
        number,
        &mut kbuf,
        size_of::<DirentHeader>() as u16,
        start_opaque,
        token,
    ) {
        Ok(n) => n,
        Err(err) => {
            release_description(desc, token);
            return Err(map_err(err));
        }
    };

    if n == 0 {
        release_description(desc, token);
        return Ok(0);
    }

    let mut out = vec![0u8; count.min(PAGE_SIZE * 2)];
    let mut out_pos = 0usize;
    let mut last_opaque = start_opaque;
    let mut saw_any = false;

    // Parse untrusted scheme dirent replies with strict bounds checks (never
    // panicking on malformed `record_len` values).
    let raw = kbuf.get(..n).unwrap_or(&[]);
    let hdr_size = size_of::<DirentHeader>();
    let mut cur = 0usize;
    while cur.saturating_add(hdr_size) <= raw.len() {
        let Some(hdr_bytes) = raw.get(cur..cur.saturating_add(hdr_size)) else {
            break;
        };
        let (Ok(ino_arr), Ok(next_arr), Ok(rlen_arr), Some(&kind)) = (
            hdr_bytes.get(0..8).unwrap_or(&[]).try_into(),
            hdr_bytes.get(8..16).unwrap_or(&[]).try_into(),
            hdr_bytes.get(16..18).unwrap_or(&[]).try_into(),
            hdr_bytes.get(18),
        ) else {
            break;
        };
        let inode = u64::from_ne_bytes(ino_arr);
        let next_opaque_id = u64::from_ne_bytes(next_arr);
        let record_len = usize::from(u16::from_ne_bytes(rlen_arr));
        let Some(next_cur) = cur.checked_add(record_len) else {
            break;
        };
        if record_len <= hdr_size || next_cur > raw.len() {
            break;
        }
        let Some(name_and_nul) = raw.get(cur.saturating_add(hdr_size)..next_cur) else {
            break;
        };
        cur = next_cur;
        saw_any = true;
        // Strip trailing NUL that Redox DirentHeader payloads include.
        let clean_name = name_and_nul.strip_suffix(&[0]).unwrap_or(name_and_nul);
        let Some(avail) = out.get_mut(out_pos..) else {
            break;
        };
        let Some(written) =
            encode_linux_dirent64(inode, next_opaque_id as i64, kind, clean_name, avail)
        else {
            break;
        };
        out_pos = out_pos.saturating_add(written);
        last_opaque = next_opaque_id;
    }

    if out_pos == 0 {
        release_description(desc, token);
        return if saw_any {
            Err(LinuxErrno::EINVAL)
        } else {
            Ok(0)
        };
    }

    let copy_res = out
        .get(..out_pos)
        .ok_or(LinuxErrno::EINVAL)
        .and_then(|src| {
            dst_slice
                .limit(out_pos)
                .ok_or(LinuxErrno::EINVAL)?
                .copy_from_slice(src)
                .map_err(map_err)
        });
    if copy_res.is_ok() {
        desc.write(token.token()).offset = last_opaque;
    }
    release_description(desc, token);
    copy_res.map(|()| out_pos)
}

/// Linux `readlinkat(2)` (and `readlink(2)` on `x86_64`).
pub(super) fn linux_readlinkat(
    dirfd_raw: i32,
    path_ptr: usize,
    buf_ptr: usize,
    bufsiz: usize,
    token: &mut CleanLockToken,
) -> LinuxResult {
    if bufsiz == 0 || (bufsiz as isize) < 0 {
        return Err(LinuxErrno::EINVAL);
    }
    let path = read_user_cstr(path_ptr)?;

    // In-kernel resolution for own-process `/proc/self/{exe,cwd,fd/<n>}` and
    // `/proc/<own_pid>/{exe,cwd,fd/<n>}` so self-introspection reflects live
    // Linux exec path, live chroot-relative cwd, and exact per-fd paths even
    // for pipes or when `kernel.sys_proc` is disabled.
    if dirfd_raw == AT_FDCWD || path.starts_with('/') {
        let (own_pid, own_tid, exec_path, cwd_fd_opt, cached_cwd, root_prefix) = {
            let cur_lock = context::current();
            let g = cur_lock.read(token.token());
            let tid = if g.linux.tid != 0 { g.linux.tid } else { g.pid };
            (
                g.pid,
                tid,
                g.linux.exec_path.clone(),
                g.linux.cwd_fd,
                g.linux.cwd_path.clone(),
                g.linux.root_prefix.clone(),
            )
        };
        let norm_abs = if path.starts_with('/') {
            normalize_posix_path("/", &path)
        } else {
            normalize_posix_path(&cached_cwd, &path)
        };

        let synthetic = if norm_abs == "/proc/thread-self" {
            Some(Ok(format!("{own_pid}/task/{own_tid}")))
        } else if is_own_proc_leaf(&norm_abs, own_pid, "exe") {
            if !exec_path.is_empty() {
                Some(Ok(exec_path))
            } else {
                #[cfg(feature = "sys_proc")]
                {
                    let img_path = AddrSpace::current().ok().and_then(|aspace| {
                        aspace
                            .acquire_read(token.downgrade())
                            .images
                            .first()
                            .map(|img| img.path.clone())
                    });
                    img_path.map(|p| Ok(fpath_to_linux_in_root(&p, &root_prefix)))
                }
                #[cfg(not(feature = "sys_proc"))]
                {
                    None
                }
            }
        } else if is_own_proc_leaf(&norm_abs, own_pid, "cwd") {
            Some(live_cwd_path(cwd_fd_opt, &cached_cwd, &root_prefix, token))
        } else if (norm_abs.starts_with("/proc/self/fd/") || norm_abs.starts_with("/proc/"))
            && let Some(target_fd) = parse_own_fd_alias(&norm_abs, own_pid)
        {
            Some(match super::lower_fd(target_fd) {
                Ok(fh) => match file_description(fh, token) {
                    Ok(fd_desc) => {
                        let res = match raw_fpath_of(&fd_desc, token) {
                            Ok(raw) => Ok(fpath_to_linux_in_root(&raw, &root_prefix)),
                            Err(_) => {
                                let num = fd_desc.read(token.token()).number;
                                Ok(format!("anon_inode:[{num}]"))
                            }
                        };
                        release_description(fd_desc, token);
                        res
                    }
                    Err(_) => Err(LinuxErrno::ENOENT),
                },
                Err(_) => Err(LinuxErrno::ENOENT),
            })
        } else {
            None
        };

        if let Some(target_res) = synthetic {
            let target = target_res?;
            let bytes = target.as_bytes();
            let copy_n = bytes.len().min(bufsiz);
            let dst = UserSlice::wo(buf_ptr, copy_n).map_err(map_err)?;
            let src = bytes.get(..copy_n).ok_or(LinuxErrno::EINVAL)?;
            dst.copy_from_slice(src).map_err(map_err)?;
            return Ok(copy_n);
        }
    }

    // Do not combine `O_NOFOLLOW` with `O_SYMLINK` here: `redoxfs` treats
    // `O_NOFOLLOW` without `O_STAT` on a symlink as `ELOOP`, whereas
    // `O_SYMLINK | O_RDONLY` opens the symlink itself.
    let desc =
        open_linux_description(dirfd_raw, &path, REDOX_O_SYMLINK | REDOX_O_RDONLY, 0, token)?;
    let (scheme, number) = {
        let d = desc.read(token.token());
        match d.scheme_ref.upgrade() {
            Ok(s) => (s, d.number),
            Err(err) => {
                drop(d);
                release_description(desc, token);
                return Err(map_err(err));
            }
        }
    };
    let read_len = bufsiz.min(PAGE_SIZE);
    let mut kbuf = vec![0u8; read_len];
    let n = match scheme.read_kernel(number, &mut kbuf, 0, 0, token) {
        Ok(n) => n,
        Err(err) if err.errno == EXDEV => match scheme.fpath_kernel(number, &mut kbuf, token) {
            Ok(n) => n,
            Err(e) => {
                release_description(desc, token);
                return Err(map_err(e));
            }
        },
        Err(err) => {
            release_description(desc, token);
            return Err(map_err(err));
        }
    };
    release_description(desc, token);
    let copy_n = n.min(bufsiz);
    let dst = UserSlice::wo(buf_ptr, copy_n).map_err(map_err)?;
    let src = kbuf.get(..copy_n).ok_or(LinuxErrno::EINVAL)?;
    dst.copy_from_slice(src).map_err(map_err)?;
    Ok(copy_n)
}

/// Linux `mkdirat(2)` (and `mkdir(2)` on `x86_64`).
pub(super) fn linux_mkdirat(
    dirfd_raw: i32,
    path_ptr: usize,
    mode: u32,
    token: &mut CleanLockToken,
) -> LinuxResult {
    let path = read_user_cstr(path_ptr)?;
    let umask = context::current().read(token.token()).linux.umask;
    let masked = ((mode & 0o7777) & !(umask & 0o777)) as usize;
    let flags = REDOX_O_CREAT | REDOX_O_DIRECTORY | REDOX_O_EXCL | masked;
    let desc = open_linux_description(dirfd_raw, &path, flags, 0, token)?;
    release_description(desc, token);
    Ok(0)
}

/// Linux `unlinkat(2)` (and `unlink(2)` / `rmdir(2)` on `x86_64`).
pub(super) fn linux_unlinkat(
    dirfd_raw: i32,
    path_ptr: usize,
    flags: u32,
    token: &mut CleanLockToken,
) -> LinuxResult {
    if flags & !AT_REMOVEDIR != 0 {
        return Err(LinuxErrno::EINVAL);
    }
    let raw_path = read_user_cstr(path_ptr)?;
    let (parent_raw, leaf, had_trailing_slash) = split_parent_leaf_raw(&raw_path)?;

    // Resolve the parent directory from the live descriptor (`cwd_fd` /
    // `dirfd`) in real filesystem order (preserving symlink+`..` and
    // non-directory parent errors).
    let parent_desc = resolve_dir_components(dirfd_raw, parent_raw, token)?;

    let parent_fpath = match raw_fpath_of(&parent_desc, token) {
        Ok(p) => p,
        Err(err) => {
            release_description(parent_desc, token);
            return Err(err);
        }
    };

    // Linux `unlink("path/")` (without `AT_REMOVEDIR`) must never delete a
    // regular file: it returns `ENOTDIR` for non-directories and `EISDIR` for
    // directories.
    if had_trailing_slash && (flags & AT_REMOVEDIR) == 0 {
        let (_, _, _, root_prefix, _) = current_ns_cwd(token);
        let parent_linux = fpath_to_linux_in_root(&parent_fpath, &root_prefix);
        let child_abs = if parent_linux == "/" {
            format!("/{leaf}")
        } else {
            format!("{parent_linux}/{leaf}")
        };
        release_description(parent_desc, token);
        let child_desc = open_linux_description(
            AT_FDCWD,
            &child_abs,
            REDOX_O_STAT | REDOX_O_NOFOLLOW,
            0,
            token,
        )?;
        let st = stat_from_description(&child_desc, token);
        release_description(child_desc, token);
        let st = st?;
        return if (st.st_mode & MODE_TYPE) == MODE_DIR {
            Err(LinuxErrno::EISDIR)
        } else {
            Err(LinuxErrno::ENOTDIR)
        };
    }

    let (ns_fd_opt, _, _, _, _) = current_ns_cwd(token);
    if let Some(ns_fd) = ns_fd_opt
        && let Some((scheme_name, parent_rel)) = split_explicit_scheme(&parent_fpath)
    {
        let scheme_name = String::from(scheme_name);
        let parent_rel = parent_rel.trim_matches('/');
        let full_rel = if parent_rel.is_empty() {
            String::from(leaf)
        } else {
            format!("{parent_rel}/{leaf}")
        };
        release_description(parent_desc, token);
        let root_desc = open_scheme_root(ns_fd, &scheme_name, token)?;
        let caller_ctx = context::current().read(token.token()).caller_ctx();
        let res = description_op(root_desc, token, |scheme, _, desc, token| {
            scheme.unlinkat(desc.number, &full_rel, flags as usize, caller_ctx, token)
        });
        return res.map(|()| 0).map_err(map_err);
    }

    // Fallback when a scheme does not report an `/scheme/<name>` fpath.
    let caller_ctx = context::current().read(token.token()).caller_ctx();
    let res = description_op(parent_desc, token, |scheme, _, desc, token| {
        scheme.unlinkat(desc.number, leaf, flags as usize, caller_ctx, token)
    });
    res.map(|()| 0).map_err(map_err)
}

/// Linux `renameat2(2)` (and `rename(2)` / `renameat(2)`).
pub(super) fn linux_renameat2(
    olddirfd: i32,
    oldpath_ptr: usize,
    newdirfd: i32,
    newpath_ptr: usize,
    flags: u32,
    token: &mut CleanLockToken,
) -> LinuxResult {
    // Current Redox scheme `frename` does not carry atomic `RENAME_NOREPLACE`
    // or `RENAME_EXCHANGE` flags; reject non-zero flags cleanly with `EINVAL`
    // rather than emulating them with a racy pre-check.
    if flags != 0 {
        return Err(LinuxErrno::EINVAL);
    }
    let old_path = read_user_cstr(oldpath_ptr)?;
    let new_path = read_user_cstr(newpath_ptr)?;
    let (old_parent_raw, old_leaf, old_trailing_slash) = split_parent_leaf_raw(&old_path)?;
    let (dst_parent_raw, dst_leaf, dst_trailing_slash) = split_parent_leaf_raw(&new_path)?;

    // Resolve both parent directories in real filesystem order from their live
    // directory descriptors (`dirfd` / `cwd_fd`). Propagate `fpath` errors
    // (such as `ENOENT` on a deleted working directory) rather than falling
    // back to the scheme root.
    let dst_parent_desc = resolve_dir_components(newdirfd, dst_parent_raw, token)?;
    let (dst_scheme_id, dst_parent_rel) = {
        let scheme_res = { dst_parent_desc.read(token.token()).scheme_ref.upgrade() };
        let scheme = match scheme_res {
            Ok(s) => s,
            Err(err) => {
                release_description(dst_parent_desc, token);
                return Err(map_err(err));
            }
        };
        let sid = scheme.scheme_id();
        let raw_fpath = match raw_fpath_of(&dst_parent_desc, token) {
            Ok(p) => p,
            Err(err) => {
                release_description(dst_parent_desc, token);
                return Err(err);
            }
        };
        let rel = match split_explicit_scheme(&raw_fpath) {
            Some((_, r)) => String::from(r.trim_matches('/')),
            None => String::from(raw_fpath.trim_matches('/')),
        };
        (sid, rel)
    };
    release_description(dst_parent_desc, token);

    let dst_rel = if dst_parent_rel.is_empty() {
        String::from(dst_leaf)
    } else {
        format!("{dst_parent_rel}/{dst_leaf}")
    };

    let (_, _, _, root_prefix, _) = current_ns_cwd(token);
    let src_parent_desc = resolve_dir_components(olddirfd, old_parent_raw, token)?;
    let src_parent_linux = match raw_fpath_of(&src_parent_desc, token) {
        Ok(s) => fpath_to_linux_in_root(&s, &root_prefix),
        Err(err) => {
            release_description(src_parent_desc, token);
            return Err(err);
        }
    };
    release_description(src_parent_desc, token);
    let src_abs = if src_parent_linux == "/" {
        format!("/{old_leaf}")
    } else {
        format!("{src_parent_linux}/{old_leaf}")
    };

    let src_desc = open_linux_description(
        AT_FDCWD,
        &src_abs,
        REDOX_O_STAT | REDOX_O_NOFOLLOW,
        0,
        token,
    )?;

    // Trailing slash on either endpoint requires the source to be a directory.
    if old_trailing_slash || dst_trailing_slash {
        let st = match stat_from_description(&src_desc, token) {
            Ok(s) => s,
            Err(err) => {
                release_description(src_desc, token);
                return Err(err);
            }
        };
        if (st.st_mode & MODE_TYPE) != MODE_DIR {
            release_description(src_desc, token);
            return Err(LinuxErrno::ENOTDIR);
        }
    }

    let src_scheme_res = { src_desc.read(token.token()).scheme_ref.upgrade() };
    let src_scheme_id = match src_scheme_res {
        Ok(s) => s.scheme_id(),
        Err(err) => {
            release_description(src_desc, token);
            return Err(map_err(err));
        }
    };
    if src_scheme_id != dst_scheme_id {
        release_description(src_desc, token);
        return Err(LinuxErrno::EXDEV);
    }

    let caller_ctx = context::current().read(token.token()).caller_ctx();
    let res = description_op(src_desc, token, |scheme, _, desc, token| {
        scheme.frename(desc.number, &dst_rel, caller_ctx, token)
    });
    res.map(|()| 0).map_err(map_err)
}

/// Linux `ftruncate(2)`.
pub(super) fn linux_ftruncate(
    fd: FileHandle,
    length: i64,
    token: &mut CleanLockToken,
) -> LinuxResult {
    let len = u64::try_from(length).map_err(|_| LinuxErrno::EINVAL)?;
    let desc = file_description(fd, token).map_err(map_err)?;
    if (desc.read(token.token()).flags as usize) & REDOX_O_STAT != 0 {
        release_description(desc, token);
        return Err(LinuxErrno::EBADF);
    }
    let res = description_op(desc, token, |scheme, _, d, token| {
        scheme.ftruncate_kernel(d.number, len, token)
    });
    res.map(|()| 0).map_err(map_err)
}

/// Linux `truncate(2)`.
pub(super) fn linux_truncate(
    path_ptr: usize,
    length: i64,
    token: &mut CleanLockToken,
) -> LinuxResult {
    let len = u64::try_from(length).map_err(|_| LinuxErrno::EINVAL)?;
    let path = read_user_cstr(path_ptr)?;
    let desc = open_linux_description(AT_FDCWD, &path, syscall::flag::O_WRONLY, 0, token)?;
    let res = description_op(desc, token, |scheme, _, d, token| {
        scheme.ftruncate_kernel(d.number, len, token)
    });
    res.map(|()| 0).map_err(map_err)
}

/// Linux `fsync(2)` / `fdatasync(2)`.
pub(super) fn linux_fsync(fd: FileHandle, token: &mut CleanLockToken) -> LinuxResult {
    let desc = file_description(fd, token).map_err(map_err)?;
    if (desc.read(token.token()).flags as usize) & REDOX_O_STAT != 0 {
        release_description(desc, token);
        return Err(LinuxErrno::EBADF);
    }
    let res = description_op(desc, token, |scheme, _, d, token| {
        scheme.fsync(d.number, token)
    });
    res.map(|()| 0).map_err(map_err)
}

/// Linux `pread64(2)` — reads at `offset` without moving the file cursor.
pub(super) fn linux_pread64(
    fd: FileHandle,
    buf_ptr: usize,
    count: usize,
    offset: i64,
    token: &mut CleanLockToken,
) -> LinuxResult {
    let off = u64::try_from(offset).map_err(|_| LinuxErrno::EINVAL)?;
    let buf = UserSlice::wo(buf_ptr, count).map_err(map_err)?;
    let desc = file_description(fd, token).map_err(map_err)?;
    let (positioned, is_opath) = {
        let d = desc.read(token.token());
        (
            d.internal_flags.contains(InternalFlags::POSITIONED),
            (d.flags as usize) & REDOX_O_STAT != 0,
        )
    };
    if is_opath {
        release_description(desc, token);
        return Err(LinuxErrno::EBADF);
    }
    if !positioned {
        release_description(desc, token);
        return Err(LinuxErrno::ESPIPE);
    }
    let res = description_op(desc, token, |scheme, _, d, token| {
        scheme.kreadoff(d.number, buf, off, d.flags, d.flags, token)
    });
    res.map_err(map_err)
}

/// Linux `pwrite64(2)` — writes at `offset` without moving the file cursor.
pub(super) fn linux_pwrite64(
    fd: FileHandle,
    buf_ptr: usize,
    count: usize,
    offset: i64,
    token: &mut CleanLockToken,
) -> LinuxResult {
    let off = u64::try_from(offset).map_err(|_| LinuxErrno::EINVAL)?;
    let buf = UserSlice::ro(buf_ptr, count).map_err(map_err)?;
    let desc = file_description(fd, token).map_err(map_err)?;
    let (positioned, is_opath) = {
        let d = desc.read(token.token());
        (
            d.internal_flags.contains(InternalFlags::POSITIONED),
            (d.flags as usize) & REDOX_O_STAT != 0,
        )
    };
    if is_opath {
        release_description(desc, token);
        return Err(LinuxErrno::EBADF);
    }
    if !positioned {
        release_description(desc, token);
        return Err(LinuxErrno::ESPIPE);
    }
    let res = description_op(desc, token, |scheme, _, d, token| {
        scheme.kwriteoff(d.number, buf, off, d.flags, d.flags, token)
    });
    res.map_err(map_err)
}

/// Linux `mremap(2)`.
pub(super) fn linux_mremap(
    old_addr: usize,
    old_size: usize,
    new_size: usize,
    flags: usize,
    new_addr: usize,
    token: &mut CleanLockToken,
) -> LinuxResult {
    let allowed = MREMAP_MAYMOVE | MREMAP_FIXED | MREMAP_DONTUNMAP;
    if flags & !allowed != 0 {
        return Err(LinuxErrno::EINVAL);
    }
    if flags & MREMAP_DONTUNMAP != 0 {
        return Err(LinuxErrno::EOPNOTSUPP);
    }
    if flags & MREMAP_FIXED != 0 && flags & MREMAP_MAYMOVE == 0 {
        return Err(LinuxErrno::EINVAL);
    }
    if old_addr % PAGE_SIZE != 0 || old_size == 0 || new_size == 0 {
        return Err(LinuxErrno::EINVAL);
    }
    let aligned_old = align_up_page(old_size).ok_or(LinuxErrno::ENOMEM)?;
    let aligned_new = align_up_page(new_size).ok_or(LinuxErrno::ENOMEM)?;

    // Preserve the existing mapping's protection flags (Redox mremap applies
    // the PROT_* bits supplied in its flags argument) and verify whether the
    // mapping is pure private anonymous memory before allowing growth.
    let addrspace = AddrSpace::current().map_err(map_err)?;
    let (prot_flags, is_pure_anon) = {
        let mut lock_token = token.token();
        let space = addrspace.acquire_read(lock_token.downgrade());
        let page = Page::containing_address(VirtualAddress::new(old_addr));
        let Some((_, grant)) = space.grants.contains(page) else {
            return Err(LinuxErrno::EFAULT);
        };
        let pure_anon = matches!(
            grant.provider,
            Provider::Allocated {
                cow_file_ref: None,
                ..
            }
        );
        (crate::context::memory::map_flags(grant.flags()), pure_anon)
    };

    // Growing a file-backed or shared mapping cannot be emulated by appending
    // private anonymous zero pages; reject cleanly until file-backed grant
    // extension is implemented.
    if aligned_new > aligned_old && !is_pure_anon {
        return Err(LinuxErrno::EOPNOTSUPP);
    }

    if flags & MREMAP_FIXED == 0 {
        if aligned_new == aligned_old {
            return Ok(old_addr);
        }
        if aligned_new < aligned_old {
            let tail_addr = old_addr
                .checked_add(aligned_new)
                .ok_or(LinuxErrno::EINVAL)?;
            let tail_len = aligned_old.saturating_sub(aligned_new);
            funmap(tail_addr, tail_len, token).map_err(map_err)?;
            return Ok(old_addr);
        }
        // Try extending in-place first when space immediately after old_addr is free.
        let tail_addr = old_addr
            .checked_add(aligned_old)
            .ok_or(LinuxErrno::ENOMEM)?;
        let grow_len = aligned_new.saturating_sub(aligned_old);
        let map = Map {
            offset: 0,
            size: grow_len,
            flags: prot_flags | MapFlags::MAP_PRIVATE | MapFlags::MAP_FIXED_NOREPLACE,
            address: tail_addr,
        };
        if MemoryScheme::fmap_anonymous(&addrspace, &map, false, MemoryType::Writeback, token)
            .is_ok()
        {
            return Ok(old_addr);
        }
        if flags & MREMAP_MAYMOVE == 0 {
            return Err(LinuxErrno::ENOMEM);
        }
    }

    let (dst_addr, redox_flags) = if flags & MREMAP_FIXED != 0 {
        if new_addr % PAGE_SIZE != 0 {
            return Err(LinuxErrno::EINVAL);
        }
        let old_end = old_addr
            .checked_add(aligned_old)
            .ok_or(LinuxErrno::EINVAL)?;
        let new_end = new_addr
            .checked_add(aligned_new)
            .ok_or(LinuxErrno::EINVAL)?;
        if old_addr < new_end && new_addr < old_end {
            return Err(LinuxErrno::EINVAL);
        }
        (
            new_addr,
            MremapFlags::FIXED_REPLACE.bits() | prot_flags.bits(),
        )
    } else {
        (0, prot_flags.bits())
    };
    mremap(
        old_addr,
        aligned_old,
        dst_addr,
        aligned_new,
        redox_flags,
        token,
    )
    .map_err(map_err)
}

/// Populates a Linux `struct statfs` from an already-open description.
fn statfs_from_description(
    desc: &Arc<LockedFileDescription>,
    buf_ptr: usize,
    token: &mut CleanLockToken,
) -> LinuxResult {
    let (scheme, number) = {
        let d = desc.read(token.token());
        (d.scheme_ref.upgrade().map_err(map_err)?, d.number)
    };
    let vfs = scheme
        .fstatvfs_kernel(number, token)
        .unwrap_or(syscall::data::StatVfs {
            f_bsize: PAGE_SIZE as u32,
            f_blocks: 0,
            f_bfree: 0,
            f_bavail: 0,
        });
    let raw_fpath = raw_fpath_of(desc, token).unwrap_or_default();
    let scheme_name = scheme_name_from_fpath(&raw_fpath);
    let bsize = if vfs.f_bsize == 0 {
        PAGE_SIZE as i64
    } else {
        i64::from(vfs.f_bsize)
    };
    let stfs = LinuxStatfs {
        f_type: fs_magic_for_scheme(scheme_name),
        f_bsize: bsize,
        f_blocks: vfs.f_blocks,
        f_bfree: vfs.f_bfree,
        f_bavail: vfs.f_bavail,
        f_files: 0,
        f_ffree: 0,
        f_fsid: [0, 0],
        f_namelen: 255,
        f_frsize: bsize,
        f_flags: 0,
        f_spare: [0; 4],
    };
    let bytes = stfs.to_bytes();
    let dst = UserSlice::wo(buf_ptr, bytes.len()).map_err(map_err)?;
    dst.copy_from_slice(&bytes).map_err(map_err)?;
    Ok(0)
}

/// Linux `statfs(2)`.
pub(super) fn linux_statfs(
    path_ptr: usize,
    buf_ptr: usize,
    token: &mut CleanLockToken,
) -> LinuxResult {
    let path = read_user_cstr(path_ptr)?;
    let desc = open_linux_description(AT_FDCWD, &path, REDOX_O_STAT, 0, token)?;
    let res = statfs_from_description(&desc, buf_ptr, token);
    release_description(desc, token);
    res
}

/// Linux `fstatfs(2)`.
pub(super) fn linux_fstatfs(
    fd: FileHandle,
    buf_ptr: usize,
    token: &mut CleanLockToken,
) -> LinuxResult {
    let desc = file_description(fd, token).map_err(map_err)?;
    let res = statfs_from_description(&desc, buf_ptr, token);
    release_description(desc, token);
    res
}

/// Linux `chroot(2)`.
///
/// Requires `euid == 0` (`EPERM` otherwise). Supports both host directory paths
/// (e.g. `"/tmp/sysroot"`) and explicit Redox scheme roots (e.g.
/// `"/scheme/ext4-linux"` for mounting an ext4 Linux rootfs) while keeping
/// `/proc`, `/sys`, `/dev`, `/tmp`, and `/run` bind-shared across the system.
pub(super) fn linux_chroot(path_ptr: usize, token: &mut CleanLockToken) -> LinuxResult {
    let euid = context::current().read(token.token()).euid;
    if euid != 0 {
        return Err(LinuxErrno::EPERM);
    }
    let path = read_user_cstr(path_ptr)?;
    let desc = open_linux_description(AT_FDCWD, &path, REDOX_O_STAT | REDOX_O_DIRECTORY, 0, token)?;
    let st = match stat_from_description(&desc, token) {
        Ok(s) => s,
        Err(err) => {
            release_description(desc, token);
            return Err(err);
        }
    };
    if (st.st_mode & MODE_TYPE) != MODE_DIR {
        release_description(desc, token);
        return Err(LinuxErrno::ENOTDIR);
    }
    let raw_fpath = raw_fpath_of(&desc, token);
    release_description(desc, token);

    let new_root = if split_explicit_scheme(&path).is_some() {
        String::from(path.trim_end_matches('/'))
    } else if let Ok(raw) = raw_fpath {
        let trimmed = raw.trim_end_matches('\0').trim_end_matches('/');
        if let Some(rest) = trimmed.strip_prefix("/scheme/file") {
            let norm = if rest.is_empty() { "/" } else { rest };
            normalize_posix_path("/", norm)
        } else if trimmed.starts_with("/scheme/") {
            String::from(trimmed)
        } else {
            redox_fpath_to_linux(trimmed)
        }
    } else {
        let (_, cwd_fd_opt, cached_cwd, root_prefix, _) = current_ns_cwd(token);
        let cur = live_cwd_path(cwd_fd_opt, &cached_cwd, &root_prefix, token).unwrap_or(cached_cwd);
        let rel = normalize_posix_path(&cur, &path);
        if root_prefix.is_empty() || root_prefix == "/" {
            rel
        } else {
            format!(
                "{}/{}",
                root_prefix.trim_end_matches('/'),
                rel.trim_start_matches('/')
            )
        }
    };

    context::current().write(token.token()).linux.root_prefix = if new_root == "/" {
        String::new()
    } else {
        new_root
    };
    Ok(0)
}

/// Linux `fchmod(2)`.
pub(super) fn linux_fchmod(fd: FileHandle, mode: u32, token: &mut CleanLockToken) -> LinuxResult {
    let desc = file_description(fd, token).map_err(map_err)?;
    if (desc.read(token.token()).flags as usize) & REDOX_O_STAT != 0 {
        release_description(desc, token);
        return Err(LinuxErrno::EBADF);
    }
    let res = description_op(desc, token, |scheme, _, d, token| {
        scheme.fchmod_kernel(d.number, (mode & 0o7777) as u16, token)
    });
    res.map(|()| 0).map_err(map_err)
}

/// Linux `fchmodat(2)` (and `chmod(2)` on `x86_64`).
pub(super) fn linux_fchmodat(
    dirfd: i32,
    path_ptr: usize,
    mode: u32,
    flags: u32,
    token: &mut CleanLockToken,
) -> LinuxResult {
    if flags & !AT_SYMLINK_NOFOLLOW != 0 {
        return Err(LinuxErrno::EINVAL);
    }
    if flags & AT_SYMLINK_NOFOLLOW != 0 {
        return Err(LinuxErrno::EOPNOTSUPP);
    }
    let path = read_user_cstr(path_ptr)?;
    let desc = open_linux_description(dirfd, &path, REDOX_O_STAT, 0, token)?;
    let res = description_op(desc, token, |scheme, _, d, token| {
        scheme.fchmod_kernel(d.number, (mode & 0o7777) as u16, token)
    });
    res.map(|()| 0).map_err(map_err)
}

/// Linux `fchown(2)`.
pub(super) fn linux_fchown(
    fd: FileHandle,
    uid: u32,
    gid: u32,
    token: &mut CleanLockToken,
) -> LinuxResult {
    let desc = file_description(fd, token).map_err(map_err)?;
    if (desc.read(token.token()).flags as usize) & REDOX_O_STAT != 0 {
        release_description(desc, token);
        return Err(LinuxErrno::EBADF);
    }
    let res = description_op(desc, token, |scheme, _, d, token| {
        scheme.fchown(d.number, uid, gid, token)
    });
    res.map(|()| 0).map_err(map_err)
}

/// Linux `fchownat(2)` (and `chown(2)` / `lchown(2)` on `x86_64`).
pub(super) fn linux_fchownat(
    dirfd: i32,
    path_ptr: usize,
    uid: u32,
    gid: u32,
    flags: u32,
    token: &mut CleanLockToken,
) -> LinuxResult {
    if flags & !(AT_EMPTY_PATH | AT_SYMLINK_NOFOLLOW) != 0 {
        return Err(LinuxErrno::EINVAL);
    }
    let path = read_user_cstr(path_ptr)?;
    if path.is_empty() && (flags & AT_EMPTY_PATH) != 0 {
        let fd = super::lower_fd(dirfd as usize)?;
        return linux_fchown(fd, uid, gid, token);
    }
    let mut open_flags = REDOX_O_STAT;
    if flags & AT_SYMLINK_NOFOLLOW != 0 {
        open_flags |= REDOX_O_NOFOLLOW;
    }
    let desc = open_linux_description(dirfd, &path, open_flags, 0, token)?;
    let res = description_op(desc, token, |scheme, _, d, token| {
        scheme.fchown(d.number, uid, gid, token)
    });
    res.map(|()| 0).map_err(map_err)
}

/// Linux `symlinkat(2)` (and `symlink(2)` on `x86_64`).
pub(super) fn linux_symlinkat(
    target_ptr: usize,
    newdirfd: i32,
    linkpath_ptr: usize,
    token: &mut CleanLockToken,
) -> LinuxResult {
    let target = read_user_cstr(target_ptr)?;
    if target.is_empty() {
        return Err(LinuxErrno::ENOENT);
    }
    let linkpath = read_user_cstr(linkpath_ptr)?;
    if linkpath.is_empty() {
        return Err(LinuxErrno::ENOENT);
    }
    let flags = REDOX_O_CREAT
        | REDOX_O_EXCL
        | REDOX_O_SYMLINK
        | REDOX_O_WRONLY
        | usize::from(syscall::flag::MODE_SYMLINK)
        | 0o777;
    let desc = open_linux_description(newdirfd, &linkpath, flags, 0, token)?;
    let target_bytes = target.as_bytes();
    let res = description_op(desc, token, |scheme, _, d, token| {
        let mut written = 0usize;
        while written < target_bytes.len() {
            let n = scheme.write_kernel(
                d.number,
                &target_bytes[written..],
                written as u64,
                d.flags,
                token,
            )?;
            if n == 0 {
                return Err(Error::new(syscall::EIO));
            }
            written += n;
        }
        Ok(())
    });
    res.map(|()| 0).map_err(map_err)
}

/// Linux `linkat(2)` (and `link(2)` on `x86_64`).
pub(super) fn linux_linkat(
    olddirfd: i32,
    oldpath_ptr: usize,
    newdirfd: i32,
    newpath_ptr: usize,
    flags: u32,
    token: &mut CleanLockToken,
) -> LinuxResult {
    if flags & !(AT_EMPTY_PATH | AT_SYMLINK_FOLLOW) != 0 {
        return Err(LinuxErrno::EINVAL);
    }
    let old_path = read_user_cstr(oldpath_ptr)?;
    let new_path = read_user_cstr(newpath_ptr)?;
    let (dst_parent_raw, dst_leaf, dst_trailing_slash) = split_parent_leaf_raw(&new_path)?;
    if dst_trailing_slash {
        return Err(LinuxErrno::ENOENT);
    }

    let dst_parent_desc = resolve_dir_components(newdirfd, dst_parent_raw, token)?;
    let (dst_scheme_id, dst_parent_rel) = {
        let scheme_res = { dst_parent_desc.read(token.token()).scheme_ref.upgrade() };
        let scheme = match scheme_res {
            Ok(s) => s,
            Err(err) => {
                release_description(dst_parent_desc, token);
                return Err(map_err(err));
            }
        };
        let sid = scheme.scheme_id();
        let raw_fpath = match raw_fpath_of(&dst_parent_desc, token) {
            Ok(p) => p,
            Err(err) => {
                release_description(dst_parent_desc, token);
                return Err(err);
            }
        };
        let rel = match split_explicit_scheme(&raw_fpath) {
            Some((_, r)) => String::from(r.trim_matches('/')),
            None => String::from(raw_fpath.trim_matches('/')),
        };
        (sid, rel)
    };
    release_description(dst_parent_desc, token);

    let dst_rel = if dst_parent_rel.is_empty() {
        String::from(dst_leaf)
    } else {
        format!("{dst_parent_rel}/{dst_leaf}")
    };

    let src_desc = if old_path.is_empty() && (flags & AT_EMPTY_PATH) != 0 {
        open_empty_path_target(olddirfd, token)?
    } else {
        let mut open_flags = REDOX_O_STAT;
        if flags & AT_SYMLINK_FOLLOW == 0 {
            open_flags |= REDOX_O_NOFOLLOW;
        }
        open_linux_description(olddirfd, &old_path, open_flags, 0, token)?
    };

    let src_scheme_res = { src_desc.read(token.token()).scheme_ref.upgrade() };
    let src_scheme_id = match src_scheme_res {
        Ok(s) => s.scheme_id(),
        Err(err) => {
            release_description(src_desc, token);
            return Err(map_err(err));
        }
    };
    if src_scheme_id != dst_scheme_id {
        release_description(src_desc, token);
        return Err(LinuxErrno::EXDEV);
    }

    let caller_ctx = context::current().read(token.token()).caller_ctx();
    let res = description_op(src_desc, token, |scheme, _, d, token| {
        scheme.flink(d.number, &dst_rel, caller_ctx, token)
    });
    res.map(|()| 0).map_err(map_err)
}

/// Parses a two-element Linux `timespec` pair for `utimensat(2)` into Redox
/// `TimeSpec` entries, preserving `UTIME_NOW` and `UTIME_OMIT` sentinels.
fn read_utimens_pair(times_ptr: usize) -> LinuxResult<[TimeSpec; 2]> {
    if times_ptr == 0 {
        let now = TimeSpec {
            tv_sec: 0,
            tv_nsec: UTIME_NOW as i32,
        };
        return Ok([now, now]);
    }
    let mut raw = [0u8; 32];
    UserSlice::ro(times_ptr, 32)
        .map_err(map_err)?
        .copy_to_slice(&mut raw)
        .map_err(map_err)?;
    let mut out = [TimeSpec::default(); 2];
    for (idx, slot) in out.iter_mut().enumerate() {
        let base = idx * 16;
        let tv_sec = i64::from_ne_bytes(
            raw[base..base + 8]
                .try_into()
                .map_err(|_| LinuxErrno::EFAULT)?,
        );
        let tv_nsec = i64::from_ne_bytes(
            raw[base + 8..base + 16]
                .try_into()
                .map_err(|_| LinuxErrno::EFAULT)?,
        );
        let valid =
            (0..1_000_000_000).contains(&tv_nsec) || tv_nsec == UTIME_NOW || tv_nsec == UTIME_OMIT;
        if !valid {
            return Err(LinuxErrno::EINVAL);
        }
        *slot = TimeSpec {
            tv_sec,
            tv_nsec: tv_nsec as i32,
        };
    }
    Ok(out)
}

/// Linux `utimensat(2)` (including `futimens(3)` when `path_ptr == 0` or
/// `path == ""` with `AT_EMPTY_PATH`).
pub(super) fn linux_utimensat(
    dirfd: i32,
    path_ptr: usize,
    times_ptr: usize,
    flags: u32,
    token: &mut CleanLockToken,
) -> LinuxResult {
    if flags & !(AT_SYMLINK_NOFOLLOW | AT_EMPTY_PATH) != 0 {
        return Err(LinuxErrno::EINVAL);
    }
    let mut times = read_utimens_pair(times_ptr)?;
    let desc = if path_ptr == 0 {
        if flags != 0 {
            return Err(LinuxErrno::EINVAL);
        }
        let fd = super::lower_fd(dirfd as usize)?;
        file_description(fd, token).map_err(map_err)?
    } else {
        let path = read_user_cstr(path_ptr)?;
        if path.is_empty() && (flags & AT_EMPTY_PATH) != 0 {
            open_empty_path_target(dirfd, token)?
        } else {
            let mut open_flags = REDOX_O_STAT;
            if flags & AT_SYMLINK_NOFOLLOW != 0 {
                open_flags |= REDOX_O_NOFOLLOW;
            }
            open_linux_description(dirfd, &path, open_flags, 0, token)?
        }
    };

    // Resolve `UTIME_NOW` and `UTIME_OMIT` in the kernel before forwarding to
    // filesystem schemes (`RedoxFS` directory updates write raw seconds/nanos
    // without interpreting Linux sentinels).
    let [atime, mtime] = &mut times;
    let atime_omit = i64::from(atime.tv_nsec) == UTIME_OMIT;
    let mtime_omit = i64::from(mtime.tv_nsec) == UTIME_OMIT;
    if atime_omit && mtime_omit {
        release_description(desc, token);
        return Ok(0);
    }
    if i64::from(atime.tv_nsec) == UTIME_NOW || i64::from(mtime.tv_nsec) == UTIME_NOW {
        let now = TimeSpec::from_nanos(crate::time::realtime(token));
        if i64::from(atime.tv_nsec) == UTIME_NOW {
            *atime = now;
        }
        if i64::from(mtime.tv_nsec) == UTIME_NOW {
            *mtime = now;
        }
    }
    if atime_omit || mtime_omit {
        let st = match kstat_from_description(&desc, token) {
            Ok(st) => st,
            Err(err) => {
                release_description(desc, token);
                return Err(err);
            }
        };
        if atime_omit {
            *atime = TimeSpec {
                tv_sec: st.stat.st_atime as i64,
                tv_nsec: st.stat.st_atime_nsec as i32,
            };
        }
        if mtime_omit {
            *mtime = TimeSpec {
                tv_sec: st.stat.st_mtime as i64,
                tv_nsec: st.stat.st_mtime_nsec as i32,
            };
        }
    }

    let res = description_op(desc, token, |scheme, _, d, token| {
        scheme.futimens_kernel(d.number, &times, token)
    });
    res.map(|()| 0).map_err(map_err)
}
