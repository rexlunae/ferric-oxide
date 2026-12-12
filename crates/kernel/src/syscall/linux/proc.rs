//! Tier 1 Linux ABI process lifecycle, thread creation (`clone`/`clone3`/
//! `fork`/`vfork`), `wait4`/`waitid`, process groups/sessions, `prlimit64`/
//! `getrlimit`/`setrlimit`, `prctl`, `ioctl`, and `robust_list` syscalls
//! (`x86_64` and `aarch64`), gated by `kernel.linux_abi`.

use alloc::{string::String, sync::Arc, vec, vec::Vec};
use core::{
    mem::size_of,
    sync::atomic::{AtomicBool, AtomicUsize, Ordering},
};

use arrayvec::ArrayString;
use ferric_linux_abi::{
    drm_evdev::{drm, evdev, ioc},
    errno::LinuxErrno,
    proc::{ioctl, prctl, rlimit, wait_flags, CloneArgs, CloneFlags, Rlimit64, CSIGNAL},
    Abi,
};
use syscall::{
    data::GlobalSchemes,
    flag::{CallFlags, F_SETFL, MODE_CHR, MODE_TYPE, O_NONBLOCK as REDOX_O_NONBLOCK},
    IntRegisters,
};

use crate::{
    context::{
        self,
        context::FdTbl,
        file::{FileDescription, FileDescriptor, KernelSchemeRef, LockedFileDescription},
        memory::AddrSpaceWrapper,
        ContextLock, LinuxContextState, LinuxSharedPending, LinuxSignalTable, VforkWait,
    },
    scheme::{proc as proc_scheme, FileHandle, OpenResult},
    sync::{CleanLockToken, RwLock},
    syscall::{
        fs::{file_description, release_description},
        usercopy::UserSlice,
    },
};

use super::{map_err, LinuxResult};

const PROC_CALL_WAITPID: u64 = 0;
const PROC_CALL_EXIT: u64 = 2;
const PROC_CALL_WAITPGID: u64 = 3;
const PROC_CALL_SETRESUGID: u64 = 4;
const PROC_CALL_SETPGID: u64 = 5;
const PROC_CALL_GETSID: u64 = 6;
const PROC_CALL_SETSID: u64 = 7;
const PROC_CALL_GETPPID: u64 = 12;
const PROC_CALL_RENAME: u64 = 13;
pub(super) const PROC_CALL_DISABLE_SETPGID: u64 = 14;
const PROC_CALL_RLIMIT: u64 = 19;

const PROC_META_WORDS: usize = 11;
const PROC_META_SIZE: usize = PROC_META_WORDS * size_of::<u32>();

const P_ALL: usize = 0;
const P_PID: usize = 1;
const P_PGID: usize = 2;

const WEXITED: u32 = 4;
const WSTOPPED: u32 = 2;
const WCONTINUED: u32 = 8;
const WNOHANG: u32 = 1;
const WNOWAIT: u32 = 0x0100_0000;

const CLD_EXITED: i32 = 1;
const CLD_KILLED: i32 = 2;
const CLD_STOPPED: i32 = 5;
const CLD_CONTINUED: i32 = 6;

const SIGINFO_SIZE: usize = 128;
const RUSAGE_SIZE: usize = 144;
const ROBUST_LIST_HEAD_SIZE: usize = 24;

/// Unique positive TID allocator for secondary `CLONE_THREAD` threads so their
/// `gettid(2)` values never collide with `procmgr` process IDs.
static NEXT_LINUX_TID: AtomicUsize = AtomicUsize::new(0x0010_0000);

/// Returns the current context's `procmgr` handle descriptor, or `ENOSYS` if
/// the process was spawned without one.
fn current_proc_description(
    token: &mut CleanLockToken,
) -> LinuxResult<(FileHandle, Arc<LockedFileDescription>)> {
    let proc_fh = context::current()
        .read(token.token())
        .linux
        .proc_fd
        .ok_or(LinuxErrno::ENOSYS)?;
    let desc = file_description(proc_fh, token).map_err(map_err)?;
    Ok((proc_fh, desc))
}

/// Issues a `procmgr` `SYS_CALL` on the current process's `proc_fd`.
pub(super) fn call_procmgr(
    buf: &mut [u8],
    flags: CallFlags,
    metadata: &[u64],
    token: &mut CleanLockToken,
) -> LinuxResult<usize> {
    let (_fh, desc) = current_proc_description(token)?;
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
    let res = scheme
        .call_kernel(number, buf, flags, metadata, token)
        .map_err(map_err);
    release_description(desc, token);
    res
}

/// Notifies `procmgr` of process-group termination (`ProcCall::Exit`) so every
/// thread in a multi-threaded Linux process is terminated and the exact exit
/// code or signal status is recorded for `wait4(2)`.
pub(super) fn terminate_process_group(status_u16: u16, token: &mut CleanLockToken) {
    let mut empty = [];
    let _ = call_procmgr(
        &mut empty,
        CallFlags::empty(),
        &[PROC_CALL_EXIT, u64::from(status_u16)],
        token,
    );
}

/// Wakes a sleeping `vfork(2)` / `CLONE_VFORK` parent if this child holds a
/// pending [`VforkWait`] rendezvous (called on child exit and successful
/// `execve(2)`).
pub(super) fn wake_vfork_parent_if_set(token: &mut CleanLockToken) {
    let wait_opt = context::current()
        .write(token.token())
        .linux
        .vfork_wait
        .take();
    let Some(wait) = wait_opt else {
        return;
    };
    wait.done.store(true, Ordering::Release);
    if let Some(parent) = wait.parent.upgrade() {
        let cpu = {
            let mut g = parent.write(token.token());
            g.unblock_no_ipi();
            g.cpu_id
        };
        context::wakeup_context(&parent, cpu, &mut token.downgrade());
    }
}

/// Reads the 44-byte `ProcMeta` snapshot from a `procmgr` handle:
/// `[pid, pgid, ppid, ruid, euid, suid, rgid, egid, sgid, ens, rns]`.
fn read_proc_meta_from_desc(
    desc: &Arc<LockedFileDescription>,
    token: &mut CleanLockToken,
) -> LinuxResult<[u32; PROC_META_WORDS]> {
    let (scheme, number, flags) = {
        let d = desc.read(token.token());
        let s = d.scheme_ref.upgrade().map_err(map_err)?;
        (s, d.number, d.flags)
    };
    let mut raw = [0u8; PROC_META_SIZE];
    let n = scheme
        .read_kernel(number, &mut raw, 0, flags, token)
        .map_err(map_err)?;
    if n < PROC_META_SIZE {
        return Err(LinuxErrno::EIO);
    }
    let mut out = [0u32; PROC_META_WORDS];
    for (idx, slot) in out.iter_mut().enumerate() {
        let off = idx.saturating_mul(4);
        let bytes: [u8; 4] = raw
            .get(off..off.saturating_add(4))
            .and_then(|s| s.try_into().ok())
            .ok_or(LinuxErrno::EIO)?;
        *slot = u32::from_ne_bytes(bytes);
    }
    Ok(out)
}

fn read_current_proc_meta(token: &mut CleanLockToken) -> LinuxResult<[u32; PROC_META_WORDS]> {
    let (_fh, desc) = current_proc_description(token)?;
    let res = read_proc_meta_from_desc(&desc, token);
    release_description(desc, token);
    res
}

/// Duplicates `desc` with `path` via `dup_kernel`, returning a wrapped
/// [`LockedFileDescription`] for either scheme-local or external results.
fn dup_desc_kernel(
    desc: &Arc<LockedFileDescription>,
    path: &[u8],
    token: &mut CleanLockToken,
) -> LinuxResult<Arc<LockedFileDescription>> {
    let (scheme, scheme_ref, number, desc_flags) = {
        let d = desc.read(token.token());
        let s = d.scheme_ref.upgrade().map_err(map_err)?;
        (s, d.scheme_ref.clone(), d.number, d.flags)
    };
    let caller = context::current().read(token.token()).caller_ctx();
    let res = scheme
        .dup_kernel(number, path, caller, token)
        .map_err(map_err)?;
    match res {
        OpenResult::SchemeLocal(new_num, internal_flags) => {
            Ok(Arc::new(RwLock::new(FileDescription {
                offset: 0,
                scheme_ref,
                number: new_num,
                flags: desc_flags,
                internal_flags,
            })))
        }
        OpenResult::External(ext_desc) => Ok(ext_desc),
    }
}

/// Linux `getppid(2)`.
pub(super) fn linux_getppid(token: &mut CleanLockToken) -> LinuxResult {
    let mut empty = [];
    call_procmgr(&mut empty, CallFlags::empty(), &[PROC_CALL_GETPPID], token)
}

/// Linux `getpgid(2)`.
pub(super) fn linux_getpgid(pid_raw: i32, token: &mut CleanLockToken) -> LinuxResult {
    if pid_raw < 0 {
        return Err(LinuxErrno::ESRCH);
    }
    let mut empty = [];
    call_procmgr(
        &mut empty,
        CallFlags::empty(),
        &[PROC_CALL_SETPGID, pid_raw as u64, u64::MAX],
        token,
    )
}

/// Linux `getpgrp(2)`.
pub(super) fn linux_getpgrp(token: &mut CleanLockToken) -> LinuxResult {
    linux_getpgid(0, token)
}

/// Linux `setpgid(2)`.
pub(super) fn linux_setpgid(
    pid_raw: i32,
    pgid_raw: i32,
    token: &mut CleanLockToken,
) -> LinuxResult {
    if pid_raw < 0 || pgid_raw < 0 {
        return Err(LinuxErrno::EINVAL);
    }
    let mut empty = [];
    call_procmgr(
        &mut empty,
        CallFlags::empty(),
        &[PROC_CALL_SETPGID, pid_raw as u64, pgid_raw as u64],
        token,
    )
    .map(|_| 0)
}

/// Linux `getsid(2)`.
pub(super) fn linux_getsid(pid_raw: i32, token: &mut CleanLockToken) -> LinuxResult {
    if pid_raw < 0 {
        return Err(LinuxErrno::ESRCH);
    }
    let mut empty = [];
    call_procmgr(
        &mut empty,
        CallFlags::empty(),
        &[PROC_CALL_GETSID, pid_raw as u64],
        token,
    )
}

/// Linux `setsid(2)`.
pub(super) fn linux_setsid(token: &mut CleanLockToken) -> LinuxResult {
    let mut empty = [];
    call_procmgr(&mut empty, CallFlags::empty(), &[PROC_CALL_SETSID], token)?;
    Ok(context::current().read(token.token()).pid)
}

/// Linux `getuid(2)` — returns the real UID from `procmgr` (falling back to
/// the kernel context's `euid` when no `procmgr` handle is attached).
pub(super) fn linux_getuid(token: &mut CleanLockToken) -> LinuxResult {
    match read_current_proc_meta(token) {
        Ok([_, _, _, ruid, _, _, _, _, _, _, _]) => Ok(ruid as usize),
        Err(LinuxErrno::ENOSYS) => Ok(context::current().read(token.token()).euid as usize),
        Err(err) => Err(err),
    }
}

/// Linux `getgid(2)` — returns the real GID from `procmgr` (falling back to
/// the kernel context's `egid` when no `procmgr` handle is attached).
pub(super) fn linux_getgid(token: &mut CleanLockToken) -> LinuxResult {
    match read_current_proc_meta(token) {
        Ok([_, _, _, _, _, _, rgid, _, _, _, _]) => Ok(rgid as usize),
        Err(LinuxErrno::ENOSYS) => Ok(context::current().read(token.token()).egid as usize),
        Err(err) => Err(err),
    }
}

/// Linux `setresuid(2)`.
pub(super) fn linux_setresuid(
    ruid: u32,
    euid: u32,
    suid: u32,
    token: &mut CleanLockToken,
) -> LinuxResult {
    let ids = [ruid, euid, suid, u32::MAX, u32::MAX, u32::MAX];
    let mut raw = [0u8; 24];
    for (dst, id) in raw.chunks_exact_mut(4).zip(ids.iter()) {
        dst.copy_from_slice(&id.to_ne_bytes());
    }
    call_procmgr(&mut raw, CallFlags::WRITE, &[PROC_CALL_SETRESUGID], token).map(|_| 0)
}

/// Linux `setresgid(2)`.
pub(super) fn linux_setresgid(
    rgid: u32,
    egid: u32,
    sgid: u32,
    token: &mut CleanLockToken,
) -> LinuxResult {
    let ids = [u32::MAX, u32::MAX, u32::MAX, rgid, egid, sgid];
    let mut raw = [0u8; 24];
    for (dst, id) in raw.chunks_exact_mut(4).zip(ids.iter()) {
        dst.copy_from_slice(&id.to_ne_bytes());
    }
    call_procmgr(&mut raw, CallFlags::WRITE, &[PROC_CALL_SETRESUGID], token).map(|_| 0)
}

/// Linux `getresuid(2)`.
pub(super) fn linux_getresuid(
    ruid_ptr: usize,
    euid_ptr: usize,
    suid_ptr: usize,
    token: &mut CleanLockToken,
) -> LinuxResult {
    let [_, _, _, ruid, euid, suid, _, _, _, _, _] = read_current_proc_meta(token)?;
    UserSlice::wo(ruid_ptr, 4)
        .map_err(map_err)?
        .copy_from_slice(&ruid.to_ne_bytes())
        .map_err(map_err)?;
    UserSlice::wo(euid_ptr, 4)
        .map_err(map_err)?
        .copy_from_slice(&euid.to_ne_bytes())
        .map_err(map_err)?;
    UserSlice::wo(suid_ptr, 4)
        .map_err(map_err)?
        .copy_from_slice(&suid.to_ne_bytes())
        .map_err(map_err)?;
    Ok(0)
}

/// Linux `getresgid(2)`.
pub(super) fn linux_getresgid(
    rgid_ptr: usize,
    egid_ptr: usize,
    sgid_ptr: usize,
    token: &mut CleanLockToken,
) -> LinuxResult {
    let [_, _, _, _, _, _, rgid, egid, sgid, _, _] = read_current_proc_meta(token)?;
    UserSlice::wo(rgid_ptr, 4)
        .map_err(map_err)?
        .copy_from_slice(&rgid.to_ne_bytes())
        .map_err(map_err)?;
    UserSlice::wo(egid_ptr, 4)
        .map_err(map_err)?
        .copy_from_slice(&egid.to_ne_bytes())
        .map_err(map_err)?;
    UserSlice::wo(sgid_ptr, 4)
        .map_err(map_err)?
        .copy_from_slice(&sgid.to_ne_bytes())
        .map_err(map_err)?;
    Ok(0)
}

/// Linux `prlimit64(2)`.
pub(super) fn linux_prlimit64(
    pid_raw: i32,
    resource: usize,
    new_ptr: usize,
    old_ptr: usize,
    token: &mut CleanLockToken,
) -> LinuxResult {
    if pid_raw < 0 {
        return Err(LinuxErrno::ESRCH);
    }
    if pid_raw != 0 {
        let cur_pid = context::current().read(token.token()).pid;
        if pid_raw as usize != cur_pid {
            return Err(LinuxErrno::EPERM);
        }
    }
    if resource >= rlimit::NLIMITS as usize {
        return Err(LinuxErrno::EINVAL);
    }

    let new_rlim = if new_ptr != 0 {
        let mut raw = [0u8; Rlimit64::SIZE];
        UserSlice::ro(new_ptr, raw.len())
            .map_err(map_err)?
            .copy_to_slice(&mut raw)
            .map_err(map_err)?;
        let parsed = Rlimit64::from_bytes(&raw);
        if parsed.rlim_cur > parsed.rlim_max {
            return Err(LinuxErrno::EINVAL);
        }
        Some(parsed)
    } else {
        None
    };

    let old_rlim = if old_ptr != 0 {
        let mut raw = [0u8; Rlimit64::SIZE];
        call_procmgr(
            &mut raw,
            CallFlags::READ,
            &[
                PROC_CALL_RLIMIT,
                resource as u64,
                CallFlags::READ.bits() as u64,
            ],
            token,
        )?;
        Some(Rlimit64::from_bytes(&raw))
    } else {
        None
    };

    if let Some(rlim) = new_rlim {
        let mut raw = rlim.to_bytes();
        call_procmgr(
            &mut raw,
            CallFlags::WRITE,
            &[
                PROC_CALL_RLIMIT,
                resource as u64,
                CallFlags::WRITE.bits() as u64,
            ],
            token,
        )?;
    }

    if let Some(old) = old_rlim {
        UserSlice::wo(old_ptr, Rlimit64::SIZE)
            .map_err(map_err)?
            .copy_from_slice(&old.to_bytes())
            .map_err(map_err)?;
    }
    Ok(0)
}

/// Linux `getrlimit(2)`.
pub(super) fn linux_getrlimit(
    resource: usize,
    old_ptr: usize,
    token: &mut CleanLockToken,
) -> LinuxResult {
    if old_ptr == 0 {
        return Err(LinuxErrno::EFAULT);
    }
    linux_prlimit64(0, resource, 0, old_ptr, token)
}

/// Linux `setrlimit(2)`.
pub(super) fn linux_setrlimit(
    resource: usize,
    new_ptr: usize,
    token: &mut CleanLockToken,
) -> LinuxResult {
    if new_ptr == 0 {
        return Err(LinuxErrno::EFAULT);
    }
    linux_prlimit64(0, resource, new_ptr, 0, token)
}

/// Linux `wait4(2)`.
pub(super) fn linux_wait4(
    pid_raw: i32,
    wstatus_ptr: usize,
    options: u32,
    rusage_ptr: usize,
    token: &mut CleanLockToken,
) -> LinuxResult {
    let allowed = wait_flags::WNOHANG | wait_flags::WUNTRACED | wait_flags::WCONTINUED;
    if options & !allowed != 0 {
        return Err(LinuxErrno::EINVAL);
    }

    let (call, target_id) = if pid_raw == -1 {
        (PROC_CALL_WAITPID, 0u64)
    } else if pid_raw > 0 {
        (PROC_CALL_WAITPID, pid_raw as u64)
    } else if pid_raw == 0 {
        (PROC_CALL_WAITPGID, 0u64)
    } else {
        let pgid = i64::from(pid_raw).checked_neg().ok_or(LinuxErrno::EINVAL)?;
        (PROC_CALL_WAITPGID, pgid as u64)
    };

    let mut status_buf = [0u8; 4];
    let waited_pid = call_procmgr(
        &mut status_buf,
        CallFlags::READ,
        &[call, target_id, u64::from(options)],
        token,
    )?;

    if waited_pid != 0 {
        if wstatus_ptr != 0 {
            UserSlice::wo(wstatus_ptr, 4)
                .map_err(map_err)?
                .copy_from_slice(&status_buf)
                .map_err(map_err)?;
        }
        if rusage_ptr != 0 {
            let zeroed = [0u8; RUSAGE_SIZE];
            UserSlice::wo(rusage_ptr, RUSAGE_SIZE)
                .map_err(map_err)?
                .copy_from_slice(&zeroed)
                .map_err(map_err)?;
        }
    }

    Ok(waited_pid)
}

/// Linux `waitid(2)`.
pub(super) fn linux_waitid(
    idtype: usize,
    id: u32,
    infop_ptr: usize,
    options: u32,
    rusage_ptr: usize,
    token: &mut CleanLockToken,
) -> LinuxResult {
    let allowed = WEXITED | WSTOPPED | WCONTINUED | WNOHANG | WNOWAIT;
    if options & !allowed != 0 || (options & (WEXITED | WSTOPPED | WCONTINUED)) == 0 {
        return Err(LinuxErrno::EINVAL);
    }
    if options & WNOWAIT != 0 {
        return Err(LinuxErrno::ENOSYS);
    }

    let (call, target_id) = match idtype {
        P_ALL => (PROC_CALL_WAITPID, 0u64),
        P_PID => {
            if id == 0 {
                return Err(LinuxErrno::EINVAL);
            }
            (PROC_CALL_WAITPID, u64::from(id))
        }
        P_PGID => {
            if id == 0 {
                return Err(LinuxErrno::EINVAL);
            }
            (PROC_CALL_WAITPGID, u64::from(id))
        }
        _ => return Err(LinuxErrno::EINVAL),
    };

    let mut wait_opts = 0u32;
    if options & WNOHANG != 0 {
        wait_opts |= wait_flags::WNOHANG;
    }
    if options & WSTOPPED != 0 {
        wait_opts |= wait_flags::WUNTRACED;
    }
    if options & WCONTINUED != 0 {
        wait_opts |= wait_flags::WCONTINUED;
    }

    let mut status_buf = [0u8; 4];
    let waited_pid = call_procmgr(
        &mut status_buf,
        CallFlags::READ,
        &[call, target_id, u64::from(wait_opts)],
        token,
    )?;

    if infop_ptr != 0 {
        let mut siginfo = [0u8; SIGINFO_SIZE];
        if waited_pid != 0 {
            let wstatus = i32::from_ne_bytes(status_buf);
            let (si_code, si_status) = if wstatus == 0xffff {
                (CLD_CONTINUED, 18i32)
            } else if (wstatus & 0xff) == 0x7f {
                (CLD_STOPPED, (wstatus >> 8) & 0xff)
            } else if (wstatus & 0x7f) != 0 {
                (CLD_KILLED, wstatus & 0x7f)
            } else {
                (CLD_EXITED, (wstatus >> 8) & 0xff)
            };
            // Linux siginfo_t: si_signo@0, si_errno@4, si_code@8, si_pid@16,
            // si_uid@20, si_status@24.
            let sigchld: i32 = 17;
            if let Some(s) = siginfo.get_mut(0..4) {
                s.copy_from_slice(&sigchld.to_ne_bytes());
            }
            if let Some(s) = siginfo.get_mut(8..12) {
                s.copy_from_slice(&si_code.to_ne_bytes());
            }
            if let Some(s) = siginfo.get_mut(16..20) {
                s.copy_from_slice(&(waited_pid as i32).to_ne_bytes());
            }
            if let Some(s) = siginfo.get_mut(24..28) {
                s.copy_from_slice(&si_status.to_ne_bytes());
            }
        }
        UserSlice::wo(infop_ptr, SIGINFO_SIZE)
            .map_err(map_err)?
            .copy_from_slice(&siginfo)
            .map_err(map_err)?;
    }

    if waited_pid != 0 && rusage_ptr != 0 {
        let zeroed = [0u8; RUSAGE_SIZE];
        UserSlice::wo(rusage_ptr, RUSAGE_SIZE)
            .map_err(map_err)?
            .copy_from_slice(&zeroed)
            .map_err(map_err)?;
    }

    Ok(0)
}

/// Linux `prctl(2)`.
pub(super) fn linux_prctl(
    option: usize,
    arg2: usize,
    _arg3: usize,
    _arg4: usize,
    _arg5: usize,
    token: &mut CleanLockToken,
) -> LinuxResult {
    match option {
        prctl::PR_SET_NAME => {
            if arg2 == 0 {
                return Err(LinuxErrno::EFAULT);
            }
            let mut raw = [0u8; 16];
            // Read up to 16 bytes, stopping at NUL or end of buffer.
            let mut len = 0usize;
            for byte_slot in &mut raw {
                let mut one = [0u8; 1];
                let addr = arg2.checked_add(len).ok_or(LinuxErrno::EFAULT)?;
                UserSlice::ro(addr, 1)
                    .map_err(map_err)?
                    .copy_to_slice(&mut one)
                    .map_err(map_err)?;
                let [byte] = one;
                if byte == 0 {
                    break;
                }
                *byte_slot = byte;
                len = len.saturating_add(1);
                if len == 15 {
                    break;
                }
            }
            let name_bytes = raw.get(..len).unwrap_or(&[]);
            let name_str = String::from_utf8_lossy(name_bytes).into_owned();
            let mut arr_name = ArrayString::new();
            for ch in name_str.chars() {
                if arr_name.try_push(ch).is_err() {
                    break;
                }
            }
            {
                let ctx = context::current();
                ctx.write(token.token()).name = arr_name;
            }
            // Best-effort sync to procmgr process name.
            let mut rename_buf = name_str.into_bytes();
            let _ = call_procmgr(
                &mut rename_buf,
                CallFlags::WRITE,
                &[PROC_CALL_RENAME],
                token,
            );
            Ok(0)
        }
        prctl::PR_GET_NAME => {
            if arg2 == 0 {
                return Err(LinuxErrno::EFAULT);
            }
            let mut out = [0u8; 16];
            {
                let ctx = context::current();
                let guard = ctx.read(token.token());
                let src = guard.name.as_bytes();
                let n = src.len().min(15);
                if let (Some(dst), Some(slice)) = (out.get_mut(..n), src.get(..n)) {
                    dst.copy_from_slice(slice);
                }
            }
            UserSlice::wo(arg2, 16)
                .map_err(map_err)?
                .copy_from_slice(&out)
                .map_err(map_err)?;
            Ok(0)
        }
        prctl::PR_SET_PDEATHSIG => {
            if arg2 > ferric_linux_abi::proc::NSIG {
                return Err(LinuxErrno::EINVAL);
            }
            context::current().write(token.token()).linux.pdeathsig = arg2 as u32;
            Ok(0)
        }
        prctl::PR_GET_PDEATHSIG => {
            let sig = context::current().read(token.token()).linux.pdeathsig as i32;
            UserSlice::wo(arg2, 4)
                .map_err(map_err)?
                .copy_from_slice(&sig.to_ne_bytes())
                .map_err(map_err)?;
            Ok(0)
        }
        prctl::PR_GET_DUMPABLE => Ok(usize::from(
            context::current().read(token.token()).linux.dumpable,
        )),
        prctl::PR_SET_DUMPABLE => {
            if arg2 > 1 {
                return Err(LinuxErrno::EINVAL);
            }
            context::current().write(token.token()).linux.dumpable = arg2 as u8;
            Ok(0)
        }
        prctl::PR_SET_NO_NEW_PRIVS => {
            if arg2 != 1 {
                return Err(LinuxErrno::EINVAL);
            }
            context::current().write(token.token()).linux.no_new_privs = true;
            Ok(0)
        }
        prctl::PR_GET_NO_NEW_PRIVS => Ok(usize::from(
            context::current().read(token.token()).linux.no_new_privs,
        )),
        _ => Err(LinuxErrno::EINVAL),
    }
}

/// Linux `ioctl(2)` baseline (descriptor flags `FIOCLEX`/`FIONCLEX`/`FIONBIO`
/// and terminal detection `TCGETS`/`TIOCGWINSZ`/`TIOCGPGRP`).
pub(super) fn linux_ioctl(
    fd: FileHandle,
    request: usize,
    arg: usize,
    token: &mut CleanLockToken,
) -> LinuxResult {
    match request {
        ioctl::FIOCLEX => {
            let ctx = context::current();
            let mut guard = ctx.read(token.token());
            let (context, mut subtoken) = guard.token_split();
            let mut files = context.files.write(subtoken.token());
            if files.get_file(fd).is_none() {
                return Err(LinuxErrno::EBADF);
            }
            files.set_cloexec(fd, true);
            Ok(0)
        }
        ioctl::FIONCLEX => {
            let ctx = context::current();
            let mut guard = ctx.read(token.token());
            let (context, mut subtoken) = guard.token_split();
            let mut files = context.files.write(subtoken.token());
            if files.get_file(fd).is_none() {
                return Err(LinuxErrno::EBADF);
            }
            files.set_cloexec(fd, false);
            Ok(0)
        }
        ioctl::FIONBIO => {
            let mut raw = [0u8; 4];
            UserSlice::ro(arg, 4)
                .map_err(map_err)?
                .copy_to_slice(&mut raw)
                .map_err(map_err)?;
            let enable = i32::from_ne_bytes(raw) != 0;
            let desc = file_description(fd, token).map_err(map_err)?;
            let (scheme, number, next_flags) = {
                let mut d = desc.write(token.token());
                let cur = d.flags as usize;
                let updated = if enable {
                    cur | REDOX_O_NONBLOCK
                } else {
                    cur & !REDOX_O_NONBLOCK
                };
                d.flags = updated as u32;
                match d.scheme_ref.upgrade() {
                    Ok(s) => (s, d.number, updated),
                    Err(err) => {
                        drop(d);
                        release_description(desc, token);
                        return Err(map_err(err));
                    }
                }
            };
            let _ = scheme.fcntl(number, F_SETFL, next_flags, token);
            release_description(desc, token);
            Ok(0)
        }
        ioctl::TCGETS | ioctl::TIOCGWINSZ | ioctl::TIOCGPGRP => {
            // Validate fd exists; non-TTY descriptors return ENOTTY per POSIX.
            let desc = file_description(fd, token).map_err(map_err)?;
            release_description(desc, token);
            Err(LinuxErrno::ENOTTY)
        }
        _ => match ioc::ty(request) {
            drm::IOCTL_BASE => linux_ioctl_drm(fd, request, arg, token),
            evdev::IOCTL_BASE => linux_ioctl_evdev(fd, request, arg, token),
            _ => {
                let desc = file_description(fd, token).map_err(map_err)?;
                release_description(desc, token);
                Err(LinuxErrno::ENOTTY)
            }
        },
    }
}

/// Dispatches a Linux DRM/KMS `ioctl` (`_IOC_TYPE == b'd'`) to a Ferric
/// `driver-graphics` scheme (`display.*`) using the `redox-ioctl::drm` flat
/// wire buffer format.
fn linux_ioctl_drm(
    fd: FileHandle,
    request: usize,
    arg: usize,
    token: &mut CleanLockToken,
) -> LinuxResult {
    let desc = file_description(fd, token).map_err(map_err)?;
    let res = (|| -> LinuxResult {
        let (scheme, number) = {
            let d = desc.read(token.token());
            (d.scheme_ref.upgrade().map_err(map_err)?, d.number)
        };
        let kstat = scheme.fstat_kernel(number, token).map_err(map_err)?;
        if (kstat.stat.st_mode & MODE_TYPE) != MODE_CHR || (kstat.rdev >> 8) != drm::MAJOR {
            return Err(LinuxErrno::ENOTTY);
        }
        let nr = ioc::nr(request);
        let Some(spec) = drm::spec_for_nr(nr) else {
            return Err(LinuxErrno::EOPNOTSUPP);
        };
        if ioc::size(request) != spec.user_size {
            return Err(LinuxErrno::EINVAL);
        }

        let mut user_struct = vec![0u8; spec.user_size];
        UserSlice::ro(arg, spec.user_size)
            .map_err(map_err)?
            .copy_to_slice(&mut user_struct)
            .map_err(map_err)?;

        let mut arr_descs: Vec<(usize, usize)> = Vec::with_capacity(spec.arrays.len());
        let mut total_wire = spec.wire_header_size;
        for arr in spec.arrays {
            let Some((ptr, byte_len)) = spec.read_array_desc(&user_struct, arr) else {
                return Err(LinuxErrno::EINVAL);
            };
            total_wire = total_wire.checked_add(byte_len).ok_or(LinuxErrno::EINVAL)?;
            if total_wire > crate::memory::PAGE_SIZE {
                return Err(LinuxErrno::EINVAL);
            }
            arr_descs.push((ptr, byte_len));
        }

        let mut wire = vec![0u8; total_wire];
        let hdr_dst = wire
            .get_mut(..spec.wire_header_size)
            .ok_or(LinuxErrno::EINVAL)?;
        if !spec.pack_header(&user_struct, hdr_dst) {
            return Err(LinuxErrno::EINVAL);
        }
        let mut cursor = spec.wire_header_size;
        for &(ptr, byte_len) in &arr_descs {
            let next = cursor.saturating_add(byte_len);
            if ptr != 0 && byte_len > 0 {
                let dst = wire.get_mut(cursor..next).ok_or(LinuxErrno::EINVAL)?;
                UserSlice::ro(ptr, byte_len)
                    .map_err(map_err)?
                    .copy_to_slice(dst)
                    .map_err(map_err)?;
            }
            cursor = next;
        }

        let call_flags = if spec.writes_back {
            CallFlags::READ | CallFlags::WRITE
        } else {
            CallFlags::WRITE
        };
        let ret = scheme
            .call_kernel(number, &mut wire, call_flags, &[u64::from(spec.nr)], token)
            .map_err(map_err)?;

        if spec.writes_back {
            let hdr_src = wire.get(..spec.wire_header_size).ok_or(LinuxErrno::EIO)?;
            if !spec.unpack_header(hdr_src, &mut user_struct) {
                return Err(LinuxErrno::EIO);
            }
            let mut cursor = spec.wire_header_size;
            for &(ptr, byte_len) in &arr_descs {
                let next = cursor.saturating_add(byte_len);
                if ptr != 0 && byte_len > 0 {
                    let src = wire.get(cursor..next).ok_or(LinuxErrno::EIO)?;
                    UserSlice::wo(ptr, byte_len)
                        .map_err(map_err)?
                        .copy_from_slice(src)
                        .map_err(map_err)?;
                }
                cursor = next;
            }
            UserSlice::wo(arg, spec.user_size)
                .map_err(map_err)?
                .copy_from_slice(&user_struct)
                .map_err(map_err)?;
        }
        Ok(ret)
    })();
    release_description(desc, token);
    res
}

/// Dispatches a Linux `evdev` `ioctl` (`_IOC_TYPE == b'E'`) to a `/dev/input/event*`
/// character device served by `devfsd` via `call_kernel`.
fn linux_ioctl_evdev(
    fd: FileHandle,
    request: usize,
    arg: usize,
    token: &mut CleanLockToken,
) -> LinuxResult {
    let desc = file_description(fd, token).map_err(map_err)?;
    let res = (|| -> LinuxResult {
        let (scheme, number) = {
            let d = desc.read(token.token());
            (d.scheme_ref.upgrade().map_err(map_err)?, d.number)
        };
        let kstat = scheme.fstat_kernel(number, token).map_err(map_err)?;
        if (kstat.stat.st_mode & MODE_TYPE) != MODE_CHR || (kstat.rdev >> 8) != evdev::INPUT_MAJOR {
            return Err(LinuxErrno::ENOTTY);
        }

        let nr = ioc::nr(request);
        let dir = ioc::dir(request);
        let size = ioc::size(request);
        if size > evdev::MAX_IOCTL_PAYLOAD || size > crate::memory::PAGE_SIZE {
            return Err(LinuxErrno::EINVAL);
        }

        let mut payload = vec![0u8; size];
        if nr == evdev::NR_GRAB {
            // Linux `EVIOCGRAB` passes the integer flag directly in `arg`.
            if size >= 4
                && let Some(dst) = payload.get_mut(..4)
            {
                dst.copy_from_slice(&(arg as i32).to_ne_bytes());
            }
        } else if (dir & ioc::WRITE) != 0 && size > 0 {
            UserSlice::ro(arg, size)
                .map_err(map_err)?
                .copy_to_slice(&mut payload)
                .map_err(map_err)?;
        }

        let mut call_flags = CallFlags::empty();
        if (dir & ioc::READ) != 0 {
            call_flags |= CallFlags::READ;
        }
        if (dir & ioc::WRITE) != 0 || nr == evdev::NR_GRAB {
            call_flags |= CallFlags::WRITE;
        }

        let ret = scheme
            .call_kernel(
                number,
                &mut payload,
                call_flags,
                &[evdev::EVDEV_CALL_TAG, request as u64],
                token,
            )
            .map_err(map_err)?;

        if (dir & ioc::READ) != 0 && size > 0 {
            UserSlice::wo(arg, size)
                .map_err(map_err)?
                .copy_from_slice(&payload)
                .map_err(map_err)?;
        }
        Ok(ret)
    })();
    release_description(desc, token);
    res
}

/// Linux `set_robust_list(2)`.
pub(super) fn linux_set_robust_list(
    head: usize,
    len: usize,
    token: &mut CleanLockToken,
) -> LinuxResult {
    if len != ROBUST_LIST_HEAD_SIZE {
        return Err(LinuxErrno::EINVAL);
    }
    let ctx = context::current();
    let mut guard = ctx.write(token.token());
    guard.linux.robust_list_head = head;
    guard.linux.robust_list_len = len;
    Ok(0)
}

/// Linux `get_robust_list(2)`.
pub(super) fn linux_get_robust_list(
    pid_raw: i32,
    head_ptr: usize,
    len_ptr: usize,
    token: &mut CleanLockToken,
) -> LinuxResult {
    if pid_raw < 0 {
        return Err(LinuxErrno::ESRCH);
    }
    let (head, len) = {
        let ctx = context::current();
        let guard = ctx.read(token.token());
        let my_tid = if guard.linux.tid != 0 {
            guard.linux.tid
        } else {
            guard.pid
        };
        if pid_raw != 0 && pid_raw as usize != my_tid && pid_raw as usize != guard.pid {
            return Err(LinuxErrno::ESRCH);
        }
        (guard.linux.robust_list_head, guard.linux.robust_list_len)
    };
    UserSlice::wo(head_ptr, size_of::<usize>())
        .map_err(map_err)?
        .copy_from_slice(&head.to_ne_bytes())
        .map_err(map_err)?;
    UserSlice::wo(len_ptr, size_of::<usize>())
        .map_err(map_err)?
        .copy_from_slice(&len.to_ne_bytes())
        .map_err(map_err)?;
    Ok(0)
}

/// Snapshots the current thread's user-mode registers + TLS register for
/// copying into a cloned child context.
struct ClonedArchState {
    int_regs: IntRegisters,
    fx_regs: crate::syscall::FloatRegisters,
    env_regs: crate::syscall::EnvRegisters,
    #[cfg(target_arch = "aarch64")]
    elr_el1: usize,
    #[cfg(target_arch = "aarch64")]
    sp_el0: usize,
    #[cfg(target_arch = "aarch64")]
    spsr_el1: usize,
}

fn capture_parent_arch_state(token: &mut CleanLockToken) -> LinuxResult<ClonedArchState> {
    let ctx = context::current();
    let guard = ctx.read(token.token());
    let regs = guard.regs().ok_or(LinuxErrno::EFAULT)?;
    let mut int_regs = IntRegisters::default();
    regs.save(&mut int_regs);
    let fx_regs = guard.get_fx_regs();
    let env_regs = guard.read_current_env_regs().map_err(map_err)?;
    Ok(ClonedArchState {
        int_regs,
        fx_regs,
        env_regs,
        #[cfg(target_arch = "aarch64")]
        elr_el1: regs.iret.elr_el1,
        #[cfg(target_arch = "aarch64")]
        sp_el0: regs.iret.sp_el0,
        #[cfg(target_arch = "aarch64")]
        spsr_el1: regs.iret.spsr_el1,
    })
}

fn install_child_arch_state(
    child: &mut context::Context,
    mut state: ClonedArchState,
    child_stack: usize,
    set_tls: Option<usize>,
) -> LinuxResult<()> {
    #[cfg(target_arch = "x86_64")]
    {
        state.int_regs.rax = 0;
        if child_stack != 0 {
            state.int_regs.rsp = child_stack;
        }
        if let Some(tls) = set_tls {
            state.env_regs.fsbase = tls as u64;
        }
    }
    #[cfg(target_arch = "aarch64")]
    {
        state.int_regs.x0 = 0;
        if child_stack != 0 {
            state.sp_el0 = child_stack;
        }
        if let Some(tls) = set_tls {
            state.env_regs.tpidr_el0 = tls;
        }
    }
    #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
    {
        let _ = (child_stack, set_tls);
    }

    let regs = child.regs_mut().ok_or(LinuxErrno::EFAULT)?;
    regs.load(&state.int_regs);
    #[cfg(target_arch = "aarch64")]
    {
        regs.iret.elr_el1 = state.elr_el1;
        regs.iret.sp_el0 = state.sp_el0;
        regs.iret.spsr_el1 = state.spsr_el1;
    }
    child.set_fx_regs(state.fx_regs);
    child.write_env_regs(state.env_regs).map_err(map_err)?;
    Ok(())
}

/// Resolves the newly created kernel [`ContextLock`] from a `procmgr` thread
/// proxy descriptor by forwarding `dup("open_via_dup")` to the kernel `proc:`
/// scheme.
fn resolve_kernel_context(
    thr_proxy: &Arc<LockedFileDescription>,
    token: &mut CleanLockToken,
) -> LinuxResult<Arc<ContextLock>> {
    let kproc_desc = dup_desc_kernel(thr_proxy, b"open_via_dup", token)?;
    let ctx_opt = {
        let d = kproc_desc.read(token.token());
        if matches!(d.scheme_ref, KernelSchemeRef::Global(GlobalSchemes::Proc)) {
            let num = d.number;
            drop(d);
            proc_scheme::context_from_handle(num, token)
        } else {
            None
        }
    };
    release_description(kproc_desc, token);
    ctx_opt.ok_or(LinuxErrno::EIO)
}

/// Core Linux `clone` implementation shared by `clone(2)`, `clone3(2)`,
/// `fork(2)`, and `vfork(2)`.
pub(super) fn linux_clone(
    raw_flags: u64,
    child_stack: usize,
    ptid_ptr: usize,
    ctid_ptr: usize,
    tls: usize,
    token: &mut CleanLockToken,
) -> LinuxResult {
    let flags = CloneFlags::from_bits_truncate(raw_flags & !CSIGNAL);
    let is_thread = flags.contains(CloneFlags::THREAD);
    let share_vm = flags.contains(CloneFlags::VM);
    let share_files = flags.contains(CloneFlags::FILES);
    let share_sighand = flags.contains(CloneFlags::SIGHAND);
    let is_vfork = flags.contains(CloneFlags::VFORK);

    // Linux validation rules (`clone(2)`):
    // - `CLONE_THREAD` requires `CLONE_SIGHAND` and `CLONE_VM`.
    // - `CLONE_SIGHAND` requires `CLONE_VM`.
    // - `CLONE_NEW*` namespaces are not supported yet.
    if is_thread && (!share_sighand || !share_vm) {
        return Err(LinuxErrno::EINVAL);
    }
    if share_sighand && !share_vm {
        return Err(LinuxErrno::EINVAL);
    }
    // Reject unsupported Linux namespace isolation flags (`CLONE_NEW*`).
    const CLONE_NEW_MASK: u64 = 0x6c02_0000;
    if (raw_flags & CLONE_NEW_MASK) != 0 {
        return Err(LinuxErrno::EINVAL);
    }

    let arch_state = capture_parent_arch_state(token)?;
    let (proc_fh, proc_desc) = current_proc_description(token)?;

    // Snapshot parent metadata, scheduler affinity, Linux context state, and
    // shared signal table.
    let (
        parent_pid,
        parent_euid,
        parent_egid,
        parent_name,
        parent_affinity,
        parent_linux,
        parent_files,
        parent_addrspace,
    ) = {
        let cur = context::current();
        let g = cur.read(token.token());
        let addrsp = g.addr_space().map_err(map_err)?.clone();
        (
            g.pid,
            g.euid,
            g.egid,
            g.name,
            g.sched_affinity.to_raw(),
            g.linux.clone(),
            Arc::clone(&g.files),
            addrsp,
        )
    };

    // Prepare address space: shared for `CLONE_VM`, CoW clone for `fork`.
    let child_addrspace: Arc<AddrSpaceWrapper> = if share_vm {
        Arc::clone(&parent_addrspace)
    } else {
        match parent_addrspace.try_clone(token) {
            Ok(cloned) => cloned,
            Err(err) => {
                release_description(proc_desc, token);
                return Err(map_err(err));
            }
        }
    };

    // Ask `procmgr` to create either a new thread in this process or a forked
    // child process with its own PID, parent linkage, and `status_hndl`.
    let (child_ctx, child_proc_desc_opt, child_tid, return_id) = if is_thread {
        let thr_proxy = match dup_desc_kernel(&proc_desc, b"new-thread", token) {
            Ok(d) => d,
            Err(err) => {
                release_description(proc_desc, token);
                return Err(err);
            }
        };
        let child_ctx_res = resolve_kernel_context(&thr_proxy, token);
        release_description(thr_proxy, token);
        release_description(proc_desc, token);
        let child_ctx = child_ctx_res?;
        let tid = NEXT_LINUX_TID.fetch_add(1, Ordering::Relaxed);
        (child_ctx, None, tid, tid)
    } else {
        let child_proc_desc = match dup_desc_kernel(&proc_desc, b"fork", token) {
            Ok(d) => d,
            Err(err) => {
                release_description(proc_desc, token);
                if !share_vm && let Ok(space) = Arc::try_unwrap(child_addrspace) {
                    space.into_drop(token);
                }
                return Err(err);
            }
        };
        release_description(proc_desc, token);

        let meta_res = read_proc_meta_from_desc(&child_proc_desc, token);
        let thr_res = meta_res.and_then(|meta| {
            let thr_proxy = dup_desc_kernel(&child_proc_desc, b"thread-0", token)?;
            let ctx_res = resolve_kernel_context(&thr_proxy, token);
            release_description(thr_proxy, token);
            ctx_res.map(|c| (meta, c))
        });
        let (meta, child_ctx) = match thr_res {
            Ok(pair) => pair,
            Err(err) => {
                release_description(child_proc_desc, token);
                if !share_vm && let Ok(space) = Arc::try_unwrap(child_addrspace) {
                    space.into_drop(token);
                }
                return Err(err);
            }
        };
        let [child_pid_u32, ..] = meta;
        let child_pid = child_pid_u32 as usize;
        (child_ctx, Some(child_proc_desc), child_pid, child_pid)
    };

    // Prepare child's file descriptor table.
    let mut dropped_old_proc_fd: Option<FileDescriptor> = None;
    let child_files = if share_files {
        if let Some(d) = child_proc_desc_opt {
            release_description(d, token);
        }
        Arc::clone(&parent_files)
    } else {
        let cloned_res = parent_files.read(token.token()).try_clone();
        let mut cloned_tbl: FdTbl = match cloned_res {
            Ok(t) => t,
            Err(err) => {
                if let Some(d) = child_proc_desc_opt {
                    release_description(d, token);
                }
                if !share_vm && let Ok(space) = Arc::try_unwrap(child_addrspace) {
                    space.into_drop(token);
                }
                return Err(map_err(err));
            }
        };
        if let Some(child_proc_desc) = child_proc_desc_opt {
            let new_fd = FileDescriptor {
                description: child_proc_desc,
            };
            match cloned_tbl.replace_upper_file(proc_fh, new_fd) {
                Ok(old) => dropped_old_proc_fd = old,
                Err((err, fd)) => {
                    release_description(fd.description, token);
                    cloned_tbl.force_close_all(token);
                    if !share_vm && let Ok(space) = Arc::try_unwrap(child_addrspace) {
                        space.into_drop(token);
                    }
                    return Err(map_err(err));
                }
            }
        }
        Arc::new(RwLock::new(cloned_tbl))
    };

    if let Some(old_fd) = dropped_old_proc_fd {
        let _ = old_fd.close(token);
    }

    // Prepare child's signal table (shared for `CLONE_SIGHAND`, cloned copy
    // otherwise).
    let child_sigactions = if share_sighand {
        if let Some(ref tbl) = parent_linux.sigactions {
            Some(Arc::clone(tbl))
        } else {
            let fresh = Arc::new(RwLock::new(LinuxSignalTable::new()));
            let cur = context::current();
            let mut g = cur.write(token.token());
            Some(Arc::clone(g.linux.sigactions.get_or_insert(fresh)))
        }
    } else {
        parent_linux
            .sigactions
            .as_ref()
            .map(|tbl| Arc::new(RwLock::new(tbl.read(token.token()).clone())))
    };

    // Thread-group pending queue: shared strictly across `CLONE_THREAD`, fresh
    // empty queue for every distinct child process (even with `CLONE_SIGHAND`).
    let child_shared_pending = if is_thread {
        if let Some(ref q) = parent_linux.shared_pending {
            Some(Arc::clone(q))
        } else {
            let fresh = Arc::new(RwLock::new(LinuxSharedPending::new()));
            let cur = context::current();
            let mut g = cur.write(token.token());
            Some(Arc::clone(g.linux.shared_pending.get_or_insert(fresh)))
        }
    } else {
        Some(Arc::new(RwLock::new(LinuxSharedPending::new())))
    };

    // Prepare optional `vfork(2)` / `CLONE_VFORK` completion rendezvous.
    let vfork_wait = if is_vfork {
        Some(Arc::new(VforkWait {
            done: AtomicBool::new(false),
            parent: Arc::downgrade(&*context::current()),
        }))
    } else {
        None
    };

    let set_tls = if flags.contains(CloneFlags::SETTLS) {
        Some(tls)
    } else {
        None
    };

    let child_linux = LinuxContextState {
        initial_brk: parent_linux.initial_brk,
        clear_child_tid: if flags.contains(CloneFlags::CHILD_CLEARTID) {
            ctid_ptr
        } else {
            0
        },
        umask: parent_linux.umask,
        exit_status: None,
        ns_fd: parent_linux.ns_fd,
        cwd_fd: parent_linux.cwd_fd,
        proc_fd: parent_linux.proc_fd,
        cwd_path: parent_linux.cwd_path,
        root_prefix: parent_linux.root_prefix,
        exec_path: parent_linux.exec_path,
        pending_exec: None,
        tid: child_tid,
        sigactions: child_sigactions,
        shared_pending: child_shared_pending,
        sigmask: parent_linux.sigmask,
        sigpending: 0,
        sigpending_pid: [0; ferric_linux_abi::proc::NSIG],
        sigaltstack: parent_linux.sigaltstack,
        robust_list_head: 0,
        robust_list_len: 0,
        no_new_privs: parent_linux.no_new_privs,
        dumpable: parent_linux.dumpable,
        pdeathsig: 0,
        vfork_wait: vfork_wait.clone(),
    };

    // Write `CLONE_PARENT_SETTID` into parent memory before starting the child.
    if flags.contains(CloneFlags::PARENT_SETTID) && ptid_ptr != 0 {
        let tid_bytes = (child_tid as i32).to_ne_bytes();
        let _ = UserSlice::wo(ptid_ptr, 4).and_then(|s| s.copy_from_slice(&tid_bytes));
    }

    // Write `CLONE_CHILD_SETTID` into the child's address space before starting
    // the child. For a private CoW address space, temporarily switch this CPU
    // to `child_addrspace` so the write faults CoW pages privately without
    // modifying the parent.
    if flags.contains(CloneFlags::CHILD_SETTID) && ctid_ptr != 0 {
        let tid_bytes = (child_tid as i32).to_ne_bytes();
        if share_vm {
            let _ = UserSlice::wo(ctid_ptr, 4).and_then(|s| s.copy_from_slice(&tid_bytes));
        } else {
            let old_space = {
                let cur = context::current();
                let mut g = cur.write(token.token());
                let (ctx, l4) = g.token_split();
                ctx.set_addr_space(Some(Arc::clone(&child_addrspace)), l4)
            };
            let _ = UserSlice::wo(ctid_ptr, 4).and_then(|s| s.copy_from_slice(&tid_bytes));
            let _ = {
                let cur = context::current();
                let mut g = cur.write(token.token());
                let (ctx, l4) = g.token_split();
                ctx.set_addr_space(old_space, l4)
            };
        }
    }

    // Populate and start the child kernel context. Explicitly drop the empty
    // initial `AddrSpace` created by `context::spawn` via `into_drop(token)` so
    // `kernel.drop_panic` never fires on implicit drop.
    let (child_start_res, old_child_space) = {
        let mut guard = child_ctx.write(token.token());
        let (child, l4) = guard.token_split();
        child.abi = Abi::Linux;
        child.pid = if is_thread { parent_pid } else { return_id };
        child.euid = parent_euid;
        child.egid = parent_egid;
        child.name = parent_name;
        child.sched_affinity.override_from(&parent_affinity);
        child.files = child_files;
        child.linux = child_linux;
        let old_space = child.set_addr_space(Some(child_addrspace), l4);
        let res = install_child_arch_state(child, arch_state, child_stack, set_tls).map(|()| {
            let _ = child.start();
            child.cpu_id
        });
        (res, old_space)
    };
    if let Some(old_space) = old_child_space
        && let Ok(space) = Arc::try_unwrap(old_space)
    {
        space.into_drop(token);
    }
    let child_cpu = child_start_res?;

    context::wakeup_context(&child_ctx, child_cpu, &mut token.downgrade());

    // For `vfork` / `CLONE_VFORK`, block the parent until the child calls
    // `execve(2)` or exits.
    if let Some(wait) = vfork_wait {
        while !wait.done.load(Ordering::Acquire) {
            {
                let cur = context::current();
                let mut g = cur.write(token.token());
                if wait.done.load(Ordering::Acquire) {
                    break;
                }
                g.block("linux_vfork");
            }
            context::switch(context::ScheduleReason::Block, token);
        }
    }

    Ok(return_id)
}

/// Linux `fork(2)`.
pub(super) fn linux_fork(token: &mut CleanLockToken) -> LinuxResult {
    linux_clone(17, 0, 0, 0, 0, token)
}

/// Linux `vfork(2)`.
pub(super) fn linux_vfork(token: &mut CleanLockToken) -> LinuxResult {
    let flags = (CloneFlags::VFORK | CloneFlags::VM).bits() | 17;
    linux_clone(flags, 0, 0, 0, 0, token)
}

/// Linux `clone3(2)`.
pub(super) fn linux_clone3(
    cl_args_ptr: usize,
    size: usize,
    token: &mut CleanLockToken,
) -> LinuxResult {
    if !(CloneArgs::MIN_SIZE..=4096).contains(&size) {
        return Err(LinuxErrno::EINVAL);
    }
    let mut raw = [0u8; CloneArgs::MIN_SIZE];
    UserSlice::ro(cl_args_ptr, raw.len())
        .map_err(map_err)?
        .copy_to_slice(&mut raw)
        .map_err(map_err)?;
    let args = CloneArgs::from_bytes(&raw);

    if args.exit_signal & !CSIGNAL != 0 {
        return Err(LinuxErrno::EINVAL);
    }
    if (args.stack == 0) != (args.stack_size == 0) {
        return Err(LinuxErrno::EINVAL);
    }
    let child_stack = if args.stack != 0 {
        args.stack
            .checked_add(args.stack_size)
            .ok_or(LinuxErrno::EINVAL)? as usize
    } else {
        0
    };

    let combined_flags = args.flags | (args.exit_signal & CSIGNAL);
    linux_clone(
        combined_flags,
        child_stack,
        args.parent_tid as usize,
        args.child_tid as usize,
        args.tls as usize,
        token,
    )
}
