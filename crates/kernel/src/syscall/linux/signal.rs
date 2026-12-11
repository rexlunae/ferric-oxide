//! Tier 1 Linux ABI signal syscalls and per-architecture `rt_sigframe`
//! delivery / `rt_sigreturn(2)` restoration (`x86_64` and `aarch64`), gated by
//! `kernel.linux_abi`.

use alloc::{sync::Arc, vec::Vec};

use ferric_linux_abi::{
    errno::LinuxErrno,
    proc::{
        sig, sig_bit, signal_default_ignores, signal_default_stops, KernelSigaction, StackT,
        MINSIGSTKSZ, NSIG, SA_NODEFER, SA_ONSTACK, SA_RESETHAND, SIG_BLOCK, SIG_DFL, SIG_IGN,
        SIG_SETMASK, SIG_UNBLOCK, SS_DISABLE, SS_ONSTACK, UNBLOCKABLE_SIGMASK,
    },
    Abi,
};
use syscall::{flag::CallFlags, FloatRegisters};

use crate::{
    context::{self, LinuxSignalTable},
    sync::{CleanLockToken, RwLock},
    syscall::{exit_this_context, usercopy::UserSlice},
};

use super::{map_err, proc::call_procmgr, LinuxResult};

const PROC_CALL_KILL: u64 = 8;

/// Ensures the current Linux context has an initialized shared signal table
/// and returns an `Arc` handle to it.
fn ensure_sigactions(token: &mut CleanLockToken) -> Arc<RwLock<crate::sync::L5, LinuxSignalTable>> {
    let ctx_lock = context::current();
    {
        let guard = ctx_lock.read(token.token());
        if let Some(ref tbl) = guard.linux.sigactions {
            return Arc::clone(tbl);
        }
    }
    let fresh = Arc::new(RwLock::new(LinuxSignalTable::new()));
    let mut guard = ctx_lock.write(token.token());
    Arc::clone(guard.linux.sigactions.get_or_insert(fresh))
}

/// Linux `rt_sigaction(2)`.
pub(super) fn linux_rt_sigaction(
    signum_raw: usize,
    act_ptr: usize,
    oldact_ptr: usize,
    sigsetsize: usize,
    token: &mut CleanLockToken,
) -> LinuxResult {
    if sigsetsize != 8 {
        return Err(LinuxErrno::EINVAL);
    }
    let signum = u32::try_from(signum_raw).map_err(|_| LinuxErrno::EINVAL)?;
    if signum == 0 || signum as usize > NSIG {
        return Err(LinuxErrno::EINVAL);
    }
    if act_ptr != 0 && matches!(signum, sig::SIGKILL | sig::SIGSTOP) {
        return Err(LinuxErrno::EINVAL);
    }
    let idx = (signum as usize).saturating_sub(1);

    let new_act = if act_ptr != 0 {
        let mut raw = [0u8; KernelSigaction::SIZE];
        let src = UserSlice::ro(act_ptr, raw.len()).map_err(map_err)?;
        src.copy_to_slice(&mut raw).map_err(map_err)?;
        let mut act = KernelSigaction::from_bytes(&raw);
        act.sa_mask &= !UNBLOCKABLE_SIGMASK;
        Some(act)
    } else {
        None
    };

    let tbl = ensure_sigactions(token);
    let old_act = {
        let mut guard = tbl.write(token.token());
        let slot = guard.actions.get_mut(idx).ok_or(LinuxErrno::EINVAL)?;
        let prev = *slot;
        if let Some(act) = new_act {
            *slot = act;
        }
        prev
    };

    if oldact_ptr != 0 {
        let dst = UserSlice::wo(oldact_ptr, KernelSigaction::SIZE).map_err(map_err)?;
        dst.copy_from_slice(&old_act.to_bytes()).map_err(map_err)?;
    }

    Ok(0)
}

/// Linux `rt_sigprocmask(2)`.
pub(super) fn linux_rt_sigprocmask(
    how: usize,
    set_ptr: usize,
    oldset_ptr: usize,
    sigsetsize: usize,
    token: &mut CleanLockToken,
) -> LinuxResult {
    if sigsetsize != 8 {
        return Err(LinuxErrno::EINVAL);
    }

    let new_set = if set_ptr != 0 {
        let mut raw = [0u8; 8];
        let src = UserSlice::ro(set_ptr, 8).map_err(map_err)?;
        src.copy_to_slice(&mut raw).map_err(map_err)?;
        Some(u64::from_ne_bytes(raw) & !UNBLOCKABLE_SIGMASK)
    } else {
        None
    };

    let old_mask = {
        let ctx_lock = context::current();
        let mut guard = ctx_lock.write(token.token());
        let old = guard.linux.sigmask;
        if let Some(set) = new_set {
            match how {
                SIG_BLOCK => guard.linux.sigmask |= set,
                SIG_UNBLOCK => guard.linux.sigmask &= !set,
                SIG_SETMASK => guard.linux.sigmask = set,
                _ => return Err(LinuxErrno::EINVAL),
            }
            guard.linux.sigmask &= !UNBLOCKABLE_SIGMASK;
        }
        old
    };

    if oldset_ptr != 0 {
        let dst = UserSlice::wo(oldset_ptr, 8).map_err(map_err)?;
        dst.copy_from_slice(&old_mask.to_ne_bytes())
            .map_err(map_err)?;
    }

    Ok(0)
}

/// Linux `rt_sigpending(2)`.
pub(super) fn linux_rt_sigpending(
    set_ptr: usize,
    sigsetsize: usize,
    token: &mut CleanLockToken,
) -> LinuxResult {
    if sigsetsize != 8 {
        return Err(LinuxErrno::EINVAL);
    }
    let (thr_pending, shared_q) = {
        let cur = context::current();
        let g = cur.read(token.token());
        (g.linux.sigpending, g.linux.shared_pending.clone())
    };
    let shared_pending = shared_q
        .as_ref()
        .map_or(0, |q| q.read(token.token()).pending);
    let pending = thr_pending | shared_pending;
    let dst = UserSlice::wo(set_ptr, 8).map_err(map_err)?;
    dst.copy_from_slice(&pending.to_ne_bytes())
        .map_err(map_err)?;
    Ok(0)
}

/// Linux `sigaltstack(2)`.
pub(super) fn linux_sigaltstack(
    ss_ptr: usize,
    old_ss_ptr: usize,
    token: &mut CleanLockToken,
) -> LinuxResult {
    let new_ss = if ss_ptr != 0 {
        let mut raw = [0u8; StackT::SIZE];
        let src = UserSlice::ro(ss_ptr, raw.len()).map_err(map_err)?;
        src.copy_to_slice(&mut raw).map_err(map_err)?;
        let ss = StackT::from_bytes(&raw);
        let allowed = SS_DISABLE | SS_ONSTACK;
        if ss.ss_flags & !allowed != 0 {
            return Err(LinuxErrno::EINVAL);
        }
        if ss.ss_flags & SS_DISABLE == 0 && (ss.ss_size as usize) < MINSIGSTKSZ {
            return Err(LinuxErrno::ENOMEM);
        }
        Some(ss)
    } else {
        None
    };

    let (old_ss, cur_sp) = {
        let ctx_lock = context::current();
        let guard = ctx_lock.read(token.token());
        let sp = guard.regs().map_or(0, |r| r.stack_pointer() as u64);
        (guard.linux.sigaltstack, sp)
    };

    let on_alt = old_ss.ss_flags & SS_DISABLE == 0
        && cur_sp >= old_ss.ss_sp
        && cur_sp < old_ss.ss_sp.saturating_add(old_ss.ss_size);

    if new_ss.is_some() && on_alt {
        return Err(LinuxErrno::EPERM);
    }

    if let Some(mut ss) = new_ss {
        if ss.ss_flags & SS_DISABLE != 0 {
            ss = StackT::default();
        } else {
            ss.ss_flags &= !SS_ONSTACK;
        }
        context::current().write(token.token()).linux.sigaltstack = ss;
    }

    if old_ss_ptr != 0 {
        let mut reported = old_ss;
        if on_alt {
            reported.ss_flags |= SS_ONSTACK;
        }
        let dst = UserSlice::wo(old_ss_ptr, StackT::SIZE).map_err(map_err)?;
        dst.copy_from_slice(&reported.to_bytes()).map_err(map_err)?;
    }

    Ok(0)
}

/// Kills every live Linux thread in `target_pid`'s thread group with `SIGKILL`
/// after validating caller credentials (`sender_euid == 0 || sender_euid == target.euid`).
fn kill_linux_thread_group(
    target_pid: usize,
    sender_euid: u32,
    token: &mut CleanLockToken,
) -> LinuxResult {
    let mut group = Vec::new();
    {
        let mut l1 = token.token();
        let mut contexts_guard = context::contexts(l1.downgrade());
        let (contexts, mut l2) = contexts_guard.token_split();
        for ctx_ref in contexts.iter() {
            let ctx_arc = &ctx_ref.0;
            let guard = ctx_arc.read(l2.token());
            if guard.abi == Abi::Linux && !guard.status.is_dead() && guard.pid == target_pid {
                if sender_euid != 0 && sender_euid != guard.euid {
                    return Err(LinuxErrno::EPERM);
                }
                group.push(Arc::clone(ctx_arc));
            }
        }
    }
    if group.is_empty() {
        return Err(LinuxErrno::ESRCH);
    }
    let sigkill_status = (sig::SIGKILL as i32) << 8;
    for member in &group {
        let cpu = {
            let mut g = member.write(token.token());
            g.being_sigkilled = true;
            g.linux.exit_status = Some(sigkill_status);
            if matches!(
                g.status,
                crate::context::Status::HardBlocked {
                    reason: crate::context::context::HardBlockedReason::Stopped,
                }
            ) {
                g.status = crate::context::Status::Runnable;
            }
            g.unblock_no_ipi();
            g.cpu_id
        };
        crate::context::wakeup_context(member, cpu, &mut token.downgrade());
    }
    let is_self = { context::current().read(token.token()).pid == target_pid };
    drop(group);
    if is_self {
        super::proc::terminate_process_group(sigkill_status as u16, token);
        exit_this_context(None, token);
    }
    Ok(0)
}

/// Bitmask of POSIX/Linux job-control stop signals discarded when `SIGCONT`
/// is generated for a process or any of its threads.
#[inline]
fn stop_signals_mask() -> u64 {
    sig_bit(sig::SIGSTOP).unwrap_or(0)
        | sig_bit(sig::SIGTSTP).unwrap_or(0)
        | sig_bit(sig::SIGTTIN).unwrap_or(0)
        | sig_bit(sig::SIGTTOU).unwrap_or(0)
}

/// Collects all live Linux threads belonging to `target_pid`.
fn collect_linux_thread_group(
    target_pid: usize,
    token: &mut CleanLockToken,
) -> Vec<Arc<context::ContextLock>> {
    let mut members = Vec::new();
    let mut l1 = token.token();
    let mut contexts_guard = context::contexts(l1.downgrade());
    let (contexts, mut l2) = contexts_guard.token_split();
    for ctx_ref in contexts.iter() {
        let ctx_arc = &ctx_ref.0;
        let guard = ctx_arc.read(l2.token());
        if guard.abi == Abi::Linux && !guard.status.is_dead() && guard.pid == target_pid {
            members.push(Arc::clone(ctx_arc));
        }
    }
    members
}

/// Discards all pending job-control stop signals (`SIGSTOP`, `SIGTSTP`,
/// `SIGTTIN`, `SIGTTOU`) from both the thread-group shared queue and every
/// thread's private pending set for `target_pid`.
fn clear_pending_stop_signals(target_pid: usize, token: &mut CleanLockToken) {
    let stop_mask = stop_signals_mask();
    let members = collect_linux_thread_group(target_pid, token);
    let mut cleared_shared = false;
    for member in &members {
        let shared = {
            let mut g = member.write(token.token());
            g.linux.sigpending &= !stop_mask;
            if !cleared_shared {
                g.linux.shared_pending.clone()
            } else {
                None
            }
        };
        if let Some(queue) = shared {
            queue.write(token.token()).pending &= !stop_mask;
            cleared_shared = true;
        }
    }
}

/// Ensures a target Linux thread group has a `LinuxSharedPending` queue and
/// queues a process-directed signal into it, waking an unblocked thread in
/// `target_pid` if one exists.
fn queue_process_signal_inner(
    target_pid: usize,
    signum: u32,
    bit: u64,
    sender_pid: i32,
    token: &mut CleanLockToken,
) -> bool {
    let members = collect_linux_thread_group(target_pid, token);
    if members.is_empty() {
        return false;
    }

    // Obtain the thread group's eagerly initialized `shared_pending` queue
    // (preserving strict PID isolation even when `CLONE_SIGHAND` is used
    // without `CLONE_THREAD`, and surviving `execve` without detachment).
    let mut queue_opt = None;
    for member in &members {
        let g = member.read(token.token());
        if let Some(ref q) = g.linux.shared_pending {
            queue_opt = Some(Arc::clone(q));
            break;
        }
    }
    let queue = if let Some(q) = queue_opt {
        q
    } else {
        let candidate = Arc::new(RwLock::new(crate::context::LinuxSharedPending::new()));
        let mut chosen = None;
        for member in &members {
            let mut g = member.write(token.token());
            let slot = g.linux.shared_pending.get_or_insert_with(|| {
                chosen
                    .as_ref()
                    .map_or_else(|| Arc::clone(&candidate), Arc::clone)
            });
            if chosen.is_none() {
                chosen = Some(Arc::clone(slot));
            }
        }
        chosen.unwrap_or(candidate)
    };

    if signum == sig::SIGCONT {
        clear_pending_stop_signals(target_pid, token);
    }

    {
        let mut qg = queue.write(token.token());
        qg.pending |= bit;
        let idx = (signum as usize).saturating_sub(1);
        if let Some(slot) = qg.pending_pid.get_mut(idx) {
            *slot = sender_pid;
        }
    }

    // Wake an eligible thread that does not block `signum`.
    let mut woke = false;
    for member in &members {
        let wake_cpu = {
            let mut g = member.write(token.token());
            if !woke && (g.linux.sigmask & bit) == 0 {
                g.unblock_no_ipi();
                Some(g.cpu_id)
            } else {
                None
            }
        };
        if let Some(cpu) = wake_cpu {
            crate::context::wakeup_context(member, cpu, &mut token.downgrade());
            woke = true;
        }
    }
    crate::scheme::linux_ipc::notify_signal_event(token);
    true
}

/// Queues `signum` on a target Linux context (from an already-authorized
/// `procmgr` process-group or cross-ABI kill request).
pub fn queue_signal_from_procmgr(
    target: &Arc<context::ContextLock>,
    signum: u32,
    sender_pid: i32,
    thread_directed: bool,
    token: &mut CleanLockToken,
) -> crate::syscall::error::Result<()> {
    let target_pid = {
        let guard = target.read(token.token());
        if guard.abi != Abi::Linux || guard.status.is_dead() {
            return Err(crate::syscall::error::Error::new(
                crate::syscall::error::ESRCH,
            ));
        }
        guard.pid
    };
    // Internal resume-only verb (`128 + SIGCONT`) sent by `procmgr` after
    // authorizing thread-directed `SIGCONT` and BEFORE unstopping threads:
    // clears all pending stop signals without enqueueing a duplicate `SIGCONT`.
    if signum == sig::SIGCONT.saturating_add(128) {
        clear_pending_stop_signals(target_pid, token);
        return Ok(());
    }
    let Some(bit) = sig_bit(signum) else {
        return Err(crate::syscall::error::Error::new(
            crate::syscall::error::EINVAL,
        ));
    };
    if !thread_directed {
        if queue_process_signal_inner(target_pid, signum, bit, sender_pid, token) {
            return Ok(());
        }
        return Err(crate::syscall::error::Error::new(
            crate::syscall::error::ESRCH,
        ));
    }
    if signum == sig::SIGCONT {
        clear_pending_stop_signals(target_pid, token);
    }
    let mut guard = target.write(token.token());
    if guard.abi != Abi::Linux || guard.status.is_dead() {
        return Err(crate::syscall::error::Error::new(
            crate::syscall::error::ESRCH,
        ));
    }
    guard.linux.sigpending |= bit;
    let idx = (signum as usize).saturating_sub(1);
    if let Some(slot) = guard.linux.sigpending_pid.get_mut(idx) {
        *slot = sender_pid;
    }
    let unblocked = (guard.linux.sigmask & bit) == 0;
    let cpu = guard.cpu_id;
    if unblocked {
        guard.unblock_no_ipi();
    }
    drop(guard);
    if unblocked {
        crate::context::wakeup_context(target, cpu, &mut token.downgrade());
    }
    crate::scheme::linux_ipc::notify_signal_event(token);
    Ok(())
}

/// Queues `signum` on a target Linux context (or its thread group when
/// `thread_directed == false`) and unblocks an eligible thread.
fn queue_signal_on_context(
    target: &Arc<context::ContextLock>,
    signum: u32,
    sender_pid: i32,
    sender_euid: u32,
    thread_directed: bool,
    token: &mut CleanLockToken,
) -> LinuxResult {
    let target_pid = {
        let guard = target.read(token.token());
        if guard.abi != Abi::Linux {
            return Err(LinuxErrno::ESRCH);
        }
        // `SIGCONT` authorization (including same-session `SIGCONT` and
        // `ruid`/`suid` rules) is decided authoritatively by `procmgr` below
        // before any pending stop signals or run state are mutated.
        if signum != sig::SIGCONT && sender_euid != 0 && sender_euid != guard.euid {
            return Err(LinuxErrno::EPERM);
        }
        guard.pid
    };
    if signum == 0 {
        return Ok(0);
    }
    let Some(bit) = sig_bit(signum) else {
        return Err(LinuxErrno::EINVAL);
    };
    if signum == sig::SIGKILL {
        return kill_linux_thread_group(target_pid, sender_euid, token);
    }
    if signum == sig::SIGCONT {
        // Delegate authorization, pending-stop clearing, and process unstop to
        // `procmgr` atomically BEFORE queuing any thread-directed `SIGCONT`.
        // For `tgkill`/`tkill`, `128 + SIGCONT` clears pending stops and
        // resumes stopped threads without enqueueing a duplicate `SIGCONT`.
        let procmgr_sig = if thread_directed {
            u64::from(sig::SIGCONT.saturating_add(128))
        } else {
            u64::from(sig::SIGCONT)
        };
        let mut empty = [];
        call_procmgr(
            &mut empty,
            CallFlags::empty(),
            &[PROC_CALL_KILL, target_pid as u64, procmgr_sig],
            token,
        )?;
        if !thread_directed {
            return Ok(0);
        }
    }
    if !thread_directed {
        return if queue_process_signal_inner(target_pid, signum, bit, sender_pid, token) {
            Ok(0)
        } else {
            Err(LinuxErrno::ESRCH)
        };
    }
    let mut guard = target.write(token.token());
    guard.linux.sigpending |= bit;
    let idx = (signum as usize).saturating_sub(1);
    if let Some(slot) = guard.linux.sigpending_pid.get_mut(idx) {
        *slot = sender_pid;
    }
    let unblocked = (guard.linux.sigmask & bit) == 0;
    let cpu = guard.cpu_id;
    if unblocked {
        guard.unblock_no_ipi();
    }
    drop(guard);
    if unblocked {
        crate::context::wakeup_context(target, cpu, &mut token.downgrade());
    }
    Ok(0)
}

/// Finds a live Linux context matching `(target_pid, optional_tid)`.
pub(super) fn find_linux_context(
    target_pid: usize,
    target_tid: Option<usize>,
    token: &mut CleanLockToken,
) -> Option<Arc<context::ContextLock>> {
    let mut l1 = token.token();
    let mut contexts_guard = context::contexts(l1.downgrade());
    let (contexts, mut l2) = contexts_guard.token_split();
    for ctx_ref in contexts.iter() {
        let ctx_arc = &ctx_ref.0;
        let guard = ctx_arc.read(l2.token());
        if guard.abi != Abi::Linux || guard.status.is_dead() {
            continue;
        }
        let effective_tid = if guard.linux.tid != 0 {
            guard.linux.tid
        } else {
            guard.pid
        };
        match target_tid {
            Some(tid) => {
                if (target_pid == 0 || guard.pid == target_pid) && effective_tid == tid {
                    return Some(Arc::clone(ctx_arc));
                }
            }
            None => {
                if guard.pid == target_pid {
                    return Some(Arc::clone(ctx_arc));
                }
            }
        }
    }
    None
}

/// Linux `kill(2)`.
pub(super) fn linux_kill(pid_raw: i32, sig_raw: i32, token: &mut CleanLockToken) -> LinuxResult {
    let signum = u32::try_from(sig_raw).map_err(|_| LinuxErrno::EINVAL)?;
    if signum as usize > NSIG {
        return Err(LinuxErrno::EINVAL);
    }
    let (caller_pid, caller_euid) = {
        let ctx = context::current();
        let g = ctx.read(token.token());
        (g.pid, g.euid)
    };

    // Route SIGSTOP and SIGCONT through `procmgr` so process-wide stopped/
    // continued state and `wait4(WUNTRACED | WCONTINUED)` notifications stay
    // authoritative across all threads and parents.
    if pid_raw > 0 && !matches!(signum, sig::SIGSTOP | sig::SIGCONT) {
        let target_pid = pid_raw as usize;
        if target_pid == caller_pid {
            let current = Arc::clone(&*context::current());
            return queue_signal_on_context(
                &current,
                signum,
                caller_pid as i32,
                caller_euid,
                false,
                token,
            );
        }
        if let Some(target) = find_linux_context(target_pid, None, token) {
            return queue_signal_on_context(
                &target,
                signum,
                caller_pid as i32,
                caller_euid,
                false,
                token,
            );
        }
    }

    // Fallback to `procmgr` for Redox processes or process-group targets.
    let target_raw = if pid_raw > 0 {
        pid_raw as usize
    } else if pid_raw == 0 {
        0usize
    } else if pid_raw == -1 {
        usize::MAX
    } else {
        // Negative pgid encoding used by Redox `ProcKillTarget::this_pgrp` / pgrp.
        pid_raw as isize as usize
    };
    let mut empty = [];
    call_procmgr(
        &mut empty,
        CallFlags::empty(),
        &[PROC_CALL_KILL, target_raw as u64, u64::from(signum)],
        token,
    )
    .map(|_| 0)
}

/// Linux `tgkill(2)`.
pub(super) fn linux_tgkill(
    tgid_raw: i32,
    tid_raw: i32,
    sig_raw: i32,
    token: &mut CleanLockToken,
) -> LinuxResult {
    if tgid_raw <= 0 || tid_raw <= 0 {
        return Err(LinuxErrno::EINVAL);
    }
    let signum = u32::try_from(sig_raw).map_err(|_| LinuxErrno::EINVAL)?;
    if signum as usize > NSIG {
        return Err(LinuxErrno::EINVAL);
    }
    let (caller_pid, caller_euid) = {
        let ctx = context::current();
        let g = ctx.read(token.token());
        (g.pid, g.euid)
    };
    let target = find_linux_context(tgid_raw as usize, Some(tid_raw as usize), token)
        .ok_or(LinuxErrno::ESRCH)?;
    queue_signal_on_context(&target, signum, caller_pid as i32, caller_euid, true, token)
}

/// Linux `tkill(2)`.
pub(super) fn linux_tkill(tid_raw: i32, sig_raw: i32, token: &mut CleanLockToken) -> LinuxResult {
    if tid_raw <= 0 {
        return Err(LinuxErrno::EINVAL);
    }
    let signum = u32::try_from(sig_raw).map_err(|_| LinuxErrno::EINVAL)?;
    if signum as usize > NSIG {
        return Err(LinuxErrno::EINVAL);
    }
    let (caller_pid, caller_euid) = {
        let ctx = context::current();
        let g = ctx.read(token.token());
        (g.pid, g.euid)
    };
    let target = find_linux_context(0, Some(tid_raw as usize), token).ok_or(LinuxErrno::ESRCH)?;
    queue_signal_on_context(&target, signum, caller_pid as i32, caller_euid, true, token)
}

/// Delivers any pending unblocked Linux signal for the current context (no-op
/// for Redox contexts). Called on syscall exit and context-switch signal check.
pub fn deliver_pending_signal(token: &mut CleanLockToken) {
    loop {
        let next_sig = {
            let ctx_lock = context::current();
            let mut guard = ctx_lock.write(token.token());
            let (ctx, mut subtoken) = guard.token_split();
            if ctx.abi != Abi::Linux {
                return;
            }
            let mask = ctx.linux.sigmask;
            let thr_deliverable = ctx.linux.sigpending & !mask;
            if thr_deliverable != 0 {
                let bit_idx = thr_deliverable.trailing_zeros() as usize;
                let bit = 1u64 << bit_idx;
                ctx.linux.sigpending &= !bit;
                let sender_pid = ctx.linux.sigpending_pid.get(bit_idx).copied().unwrap_or(0);
                (
                    bit_idx.saturating_add(1) as u32,
                    bit,
                    sender_pid,
                    mask,
                    ctx.linux.sigaltstack,
                    ctx.linux.sigactions.clone(),
                )
            } else if let Some(ref shared_q) = ctx.linux.shared_pending {
                let mut qg = shared_q.write(subtoken.token());
                let shared_deliverable = qg.pending & !mask;
                if shared_deliverable == 0 {
                    return;
                }
                let bit_idx = shared_deliverable.trailing_zeros() as usize;
                let bit = 1u64 << bit_idx;
                qg.pending &= !bit;
                let sender_pid = qg.pending_pid.get(bit_idx).copied().unwrap_or(0);
                drop(qg);
                (
                    bit_idx.saturating_add(1) as u32,
                    bit,
                    sender_pid,
                    mask,
                    ctx.linux.sigaltstack,
                    ctx.linux.sigactions.clone(),
                )
            } else {
                return;
            }
        };

        let (signum, sig_bit_val, sender_pid, oldmask, altstack, sigactions_opt) = next_sig;
        let idx = (signum as usize).saturating_sub(1);
        let action = if let Some(ref tbl) = sigactions_opt {
            let mut guard = tbl.write(token.token());
            let act = guard.actions.get(idx).copied().unwrap_or_default();
            if act.sa_handler != SIG_DFL
                && act.sa_handler != SIG_IGN
                && (act.sa_flags & SA_RESETHAND) != 0
                && let Some(slot) = guard.actions.get_mut(idx)
            {
                slot.sa_handler = SIG_DFL;
            }
            act
        } else {
            KernelSigaction::default()
        };

        if action.sa_handler == SIG_IGN {
            continue;
        }
        if action.sa_handler == SIG_DFL {
            if signal_default_ignores(signum) {
                continue;
            }
            if signal_default_stops(signum) {
                // Report exact default stop signal (`128 + signum`) to `procmgr`
                // so `wait4(WUNTRACED)` observes the real `WSTOPSIG` (`SIGTSTP`,
                // `SIGTTIN`, `SIGTTOU`, or `SIGSTOP`).
                let my_pid = context::current().read(token.token()).pid;
                let mut empty = [];
                if call_procmgr(
                    &mut empty,
                    CallFlags::empty(),
                    &[
                        PROC_CALL_KILL,
                        my_pid as u64,
                        u64::from(signum.saturating_add(128)),
                    ],
                    token,
                )
                .is_err()
                {
                    let cur = context::current();
                    cur.write(token.token()).status = crate::context::Status::HardBlocked {
                        reason: crate::context::context::HardBlockedReason::Stopped,
                    };
                }
                context::switch(context::ScheduleReason::Block, token);
                continue;
            }
            // Fatal default signal: record signal wait status (`signum << 8`)
            // and terminate the process group cleanly.
            let sig_status = ((signum & 0x7f) as u16) << 8;
            {
                let ctx_lock = context::current();
                ctx_lock.write(token.token()).linux.exit_status = Some(i32::from(sig_status));
            }
            super::proc::terminate_process_group(sig_status, token);
            exit_this_context(None, token);
        }

        // User-defined handler: set up architecture-specific `rt_sigframe`.
        let delivered = deliver_user_frame(signum, sender_pid, action, oldmask, altstack, token);
        if delivered.is_ok() {
            let mut new_mask = oldmask | (action.sa_mask & !UNBLOCKABLE_SIGMASK);
            if action.sa_flags & SA_NODEFER == 0 {
                new_mask |= sig_bit_val & !UNBLOCKABLE_SIGMASK;
            }
            context::current().write(token.token()).linux.sigmask = new_mask;
            return;
        }

        // Failed to write signal frame (unmapped stack or missing restorer):
        // Linux terminates the process with SIGSEGV.
        let segv_status = (sig::SIGSEGV as u16) << 8;
        {
            let ctx_lock = context::current();
            ctx_lock.write(token.token()).linux.exit_status = Some(i32::from(segv_status));
        }
        super::proc::terminate_process_group(segv_status, token);
        exit_this_context(None, token);
    }
}

#[cfg(target_arch = "x86_64")]
fn deliver_user_frame(
    signum: u32,
    sender_pid: i32,
    action: KernelSigaction,
    oldmask: u64,
    altstack: StackT,
    token: &mut CleanLockToken,
) -> LinuxResult<()> {
    use ferric_linux_abi::proc::{X86_64RtSigFrame, SA_RESTORER};

    if action.sa_flags & SA_RESTORER == 0 || action.sa_restorer == 0 {
        return Err(LinuxErrno::EFAULT);
    }

    let (mut frame, target_sp) = {
        let ctx_lock = context::current();
        let guard = ctx_lock.read(token.token());
        let regs = guard.regs().ok_or(LinuxErrno::EFAULT)?;
        let cur_rsp = regs.iret.rsp as u64;
        let on_alt = altstack.ss_flags & SS_DISABLE == 0
            && cur_rsp >= altstack.ss_sp
            && cur_rsp < altstack.ss_sp.saturating_add(altstack.ss_size);
        let stack_top = if (action.sa_flags & SA_ONSTACK) != 0
            && (altstack.ss_flags & SS_DISABLE) == 0
            && !on_alt
        {
            altstack.ss_sp.saturating_add(altstack.ss_size)
        } else {
            // Respect the 128-byte SysV AMD64 red zone below the current rsp.
            cur_rsp.checked_sub(128).ok_or(LinuxErrno::EFAULT)?
        };
        // Align so handler entry `rsp` is `16*k + 8` (16-byte aligned before
        // the pushed `pretcode` return address).
        let raw_base = stack_top
            .checked_sub(X86_64RtSigFrame::SIZE as u64)
            .ok_or(LinuxErrno::EFAULT)?;
        let frame_base = (raw_base & !0xfu64)
            .checked_sub(8)
            .ok_or(LinuxErrno::EFAULT)?;

        let fx = guard.get_fx_regs();
        let mut fpstate = [0u8; 512];
        let fx_bytes: &[u8] = &fx;
        let copy_len = fx_bytes.len().min(fpstate.len());
        if let (Some(dst), Some(src)) = (fpstate.get_mut(..copy_len), fx_bytes.get(..copy_len)) {
            dst.copy_from_slice(src);
        }

        let frame = X86_64RtSigFrame {
            pretcode: action.sa_restorer,
            si_signo: signum as i32,
            si_pid: sender_pid,
            r8: regs.scratch.r8 as u64,
            r9: regs.scratch.r9 as u64,
            r10: regs.scratch.r10 as u64,
            r11: regs.scratch.r11 as u64,
            r12: regs.preserved.r12 as u64,
            r13: regs.preserved.r13 as u64,
            r14: regs.preserved.r14 as u64,
            r15: regs.preserved.r15 as u64,
            rdi: regs.scratch.rdi as u64,
            rsi: regs.scratch.rsi as u64,
            rbp: regs.preserved.rbp as u64,
            rbx: regs.preserved.rbx as u64,
            rdx: regs.scratch.rdx as u64,
            rax: regs.scratch.rax as u64,
            rcx: regs.scratch.rcx as u64,
            rsp: cur_rsp,
            rip: regs.iret.rip as u64,
            eflags: regs.iret.rflags as u64,
            oldmask,
            uc_stack: altstack,
            fpstate_ptr: frame_base.saturating_add(X86_64RtSigFrame::FPSTATE_OFF as u64),
            fpstate,
        };
        (frame, frame_base)
    };
    let _ = &mut frame;

    let bytes = frame.to_bytes();
    let dst = UserSlice::wo(target_sp as usize, bytes.len()).map_err(map_err)?;
    dst.copy_from_slice(&bytes).map_err(map_err)?;

    let ctx_lock = context::current();
    let mut guard = ctx_lock.write(token.token());
    let regs = guard.regs_mut().ok_or(LinuxErrno::EFAULT)?;
    regs.iret.rsp = target_sp as usize;
    regs.iret.rip = action.sa_handler as usize;
    regs.scratch.rdi = signum as usize;
    regs.scratch.rsi = (target_sp as usize).saturating_add(X86_64RtSigFrame::SIGINFO_OFF);
    regs.scratch.rdx = (target_sp as usize).saturating_add(X86_64RtSigFrame::UCONTEXT_OFF);
    // Clear DF per SysV AMD64 ABI before entering signal handler.
    regs.iret.rflags &= !0x0400usize;
    Ok(())
}

#[cfg(target_arch = "aarch64")]
fn deliver_user_frame(
    signum: u32,
    sender_pid: i32,
    action: KernelSigaction,
    oldmask: u64,
    altstack: StackT,
    token: &mut CleanLockToken,
) -> LinuxResult<()> {
    use ferric_linux_abi::proc::Aarch64RtSigFrame;

    if action.sa_restorer == 0 {
        return Err(LinuxErrno::EFAULT);
    }

    let (frame, target_sp) = {
        let ctx_lock = context::current();
        let guard = ctx_lock.read(token.token());
        let regs = guard.regs().ok_or(LinuxErrno::EFAULT)?;
        let cur_sp = regs.iret.sp_el0 as u64;
        let on_alt = altstack.ss_flags & SS_DISABLE == 0
            && cur_sp >= altstack.ss_sp
            && cur_sp < altstack.ss_sp.saturating_add(altstack.ss_size);
        let stack_top = if (action.sa_flags & SA_ONSTACK) != 0
            && (altstack.ss_flags & SS_DISABLE) == 0
            && !on_alt
        {
            altstack.ss_sp.saturating_add(altstack.ss_size)
        } else {
            cur_sp
        };
        let frame_base = stack_top
            .checked_sub(Aarch64RtSigFrame::SIZE as u64)
            .ok_or(LinuxErrno::EFAULT)?
            & !0xfu64;

        let saved_regs = [
            regs.scratch.x0 as u64,
            regs.scratch.x1 as u64,
            regs.scratch.x2 as u64,
            regs.scratch.x3 as u64,
            regs.scratch.x4 as u64,
            regs.scratch.x5 as u64,
            regs.scratch.x6 as u64,
            regs.scratch.x7 as u64,
            regs.scratch.x8 as u64,
            regs.scratch.x9 as u64,
            regs.scratch.x10 as u64,
            regs.scratch.x11 as u64,
            regs.scratch.x12 as u64,
            regs.scratch.x13 as u64,
            regs.scratch.x14 as u64,
            regs.scratch.x15 as u64,
            regs.scratch.x16 as u64,
            regs.scratch.x17 as u64,
            regs.scratch.x18 as u64,
            regs.preserved.x19 as u64,
            regs.preserved.x20 as u64,
            regs.preserved.x21 as u64,
            regs.preserved.x22 as u64,
            regs.preserved.x23 as u64,
            regs.preserved.x24 as u64,
            regs.preserved.x25 as u64,
            regs.preserved.x26 as u64,
            regs.preserved.x27 as u64,
            regs.preserved.x28 as u64,
            regs.preserved.x29 as u64,
            regs.preserved.x30 as u64,
        ];
        let fx = guard.get_fx_regs();
        let frame = Aarch64RtSigFrame {
            si_signo: signum as i32,
            si_pid: sender_pid,
            regs: saved_regs,
            sp: cur_sp,
            pc: regs.iret.elr_el1 as u64,
            pstate: regs.iret.spsr_el1 as u64,
            oldmask,
            uc_stack: altstack,
            fpsr: fx.fpsr,
            fpcr: fx.fpcr,
            vregs: fx.fp_simd_regs,
        };
        (frame, frame_base)
    };

    let bytes = frame.to_bytes();
    let dst = UserSlice::wo(target_sp as usize, bytes.len()).map_err(map_err)?;
    dst.copy_from_slice(&bytes).map_err(map_err)?;

    let ctx_lock = context::current();
    let mut guard = ctx_lock.write(token.token());
    let regs = guard.regs_mut().ok_or(LinuxErrno::EFAULT)?;
    regs.iret.sp_el0 = target_sp as usize;
    regs.iret.elr_el1 = action.sa_handler as usize;
    regs.preserved.x30 = action.sa_restorer as usize;
    regs.scratch.x0 = signum as usize;
    regs.scratch.x1 = (target_sp as usize).saturating_add(Aarch64RtSigFrame::SIGINFO_OFF);
    regs.scratch.x2 = (target_sp as usize).saturating_add(Aarch64RtSigFrame::UCONTEXT_OFF);
    Ok(())
}

#[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
fn deliver_user_frame(
    _signum: u32,
    _sender_pid: i32,
    _action: KernelSigaction,
    _oldmask: u64,
    _altstack: StackT,
    _token: &mut CleanLockToken,
) -> LinuxResult<()> {
    Err(LinuxErrno::ENOSYS)
}

/// Linux `rt_sigreturn(2)` — restores full CPU context and signal mask from
/// the `rt_sigframe` on the user stack.
#[cfg(target_arch = "x86_64")]
pub(super) fn linux_rt_sigreturn(token: &mut CleanLockToken) -> LinuxResult {
    use ferric_linux_abi::proc::X86_64RtSigFrame;

    // `ret` from the signal handler popped `pretcode` (8 bytes), so the frame
    // begins at `rsp - 8`.
    let frame_base = {
        let ctx_lock = context::current();
        let guard = ctx_lock.read(token.token());
        let regs = guard.regs().ok_or(LinuxErrno::EFAULT)?;
        regs.iret.rsp.checked_sub(8).ok_or(LinuxErrno::EFAULT)?
    };

    let mut raw = [0u8; X86_64RtSigFrame::SIZE];
    let src = UserSlice::ro(frame_base, raw.len()).map_err(map_err)?;
    src.copy_to_slice(&mut raw).map_err(map_err)?;
    let frame = X86_64RtSigFrame::from_bytes(&raw);

    if (frame.rip as usize) >= crate::USER_END_OFFSET
        || (frame.rsp as usize) >= crate::USER_END_OFFSET
    {
        return Err(LinuxErrno::EFAULT);
    }

    let mut restored_fx = FloatRegisters::default();
    let fx_dst: &mut [u8] = &mut restored_fx;
    let copy_len = fx_dst.len().min(frame.fpstate.len());
    if let (Some(dst), Some(src)) = (fx_dst.get_mut(..copy_len), frame.fpstate.get(..copy_len)) {
        dst.copy_from_slice(src);
    }

    let ctx_lock = context::current();
    let mut guard = ctx_lock.write(token.token());
    guard.linux.sigmask = frame.oldmask & !UNBLOCKABLE_SIGMASK;
    guard.set_fx_regs(restored_fx);
    let regs = guard.regs_mut().ok_or(LinuxErrno::EFAULT)?;
    regs.scratch.r8 = frame.r8 as usize;
    regs.scratch.r9 = frame.r9 as usize;
    regs.scratch.r10 = frame.r10 as usize;
    regs.scratch.r11 = frame.r11 as usize;
    regs.preserved.r12 = frame.r12 as usize;
    regs.preserved.r13 = frame.r13 as usize;
    regs.preserved.r14 = frame.r14 as usize;
    regs.preserved.r15 = frame.r15 as usize;
    regs.scratch.rdi = frame.rdi as usize;
    regs.scratch.rsi = frame.rsi as usize;
    regs.preserved.rbp = frame.rbp as usize;
    regs.preserved.rbx = frame.rbx as usize;
    regs.scratch.rdx = frame.rdx as usize;
    regs.scratch.rax = frame.rax as usize;
    regs.scratch.rcx = frame.rcx as usize;
    regs.iret.rsp = frame.rsp as usize;
    regs.iret.rip = frame.rip as usize;
    // Preserve kernel-controlled RFLAGS bits (IF=1, IOPL=0), restore user
    // status flags (CF/PF/AF/ZF/SF/DF/OF), and set synthetic bit 15 (`0x8000`)
    // so `syscall_instruction` returns via full-register `iretq` preserving
    // live `rcx` and `r11`.
    let user_rflags_mask: usize = 0x0000_0dd5;
    let force_full_iret: usize = 0x0000_8000;
    regs.iret.rflags = (regs.iret.rflags & !user_rflags_mask)
        | ((frame.eflags as usize) & user_rflags_mask)
        | force_full_iret;
    Ok(frame.rax as usize)
}

/// Linux `rt_sigreturn(2)` on `aarch64`.
#[cfg(target_arch = "aarch64")]
pub(super) fn linux_rt_sigreturn(token: &mut CleanLockToken) -> LinuxResult {
    use ferric_linux_abi::proc::Aarch64RtSigFrame;

    let frame_base = {
        let ctx_lock = context::current();
        let guard = ctx_lock.read(token.token());
        let regs = guard.regs().ok_or(LinuxErrno::EFAULT)?;
        regs.iret.sp_el0
    };

    let mut raw = [0u8; Aarch64RtSigFrame::SIZE];
    let src = UserSlice::ro(frame_base, raw.len()).map_err(map_err)?;
    src.copy_to_slice(&mut raw).map_err(map_err)?;
    let frame = Aarch64RtSigFrame::from_bytes(&raw);

    if (frame.pc as usize) >= crate::USER_END_OFFSET
        || (frame.sp as usize) >= crate::USER_END_OFFSET
    {
        return Err(LinuxErrno::EFAULT);
    }

    let restored_fx = FloatRegisters {
        fp_simd_regs: frame.vregs,
        fpsr: frame.fpsr,
        fpcr: frame.fpcr,
    };

    let ctx_lock = context::current();
    let mut guard = ctx_lock.write(token.token());
    guard.linux.sigmask = frame.oldmask & !UNBLOCKABLE_SIGMASK;
    guard.set_fx_regs(restored_fx);
    let regs = guard.regs_mut().ok_or(LinuxErrno::EFAULT)?;
    let [x0, x1, x2, x3, x4, x5, x6, x7, x8, x9, x10, x11, x12, x13, x14, x15, x16, x17, x18, x19, x20, x21, x22, x23, x24, x25, x26, x27, x28, x29, x30] =
        frame.regs;
    regs.scratch.x0 = x0 as usize;
    regs.scratch.x1 = x1 as usize;
    regs.scratch.x2 = x2 as usize;
    regs.scratch.x3 = x3 as usize;
    regs.scratch.x4 = x4 as usize;
    regs.scratch.x5 = x5 as usize;
    regs.scratch.x6 = x6 as usize;
    regs.scratch.x7 = x7 as usize;
    regs.scratch.x8 = x8 as usize;
    regs.scratch.x9 = x9 as usize;
    regs.scratch.x10 = x10 as usize;
    regs.scratch.x11 = x11 as usize;
    regs.scratch.x12 = x12 as usize;
    regs.scratch.x13 = x13 as usize;
    regs.scratch.x14 = x14 as usize;
    regs.scratch.x15 = x15 as usize;
    regs.scratch.x16 = x16 as usize;
    regs.scratch.x17 = x17 as usize;
    regs.scratch.x18 = x18 as usize;
    regs.preserved.x19 = x19 as usize;
    regs.preserved.x20 = x20 as usize;
    regs.preserved.x21 = x21 as usize;
    regs.preserved.x22 = x22 as usize;
    regs.preserved.x23 = x23 as usize;
    regs.preserved.x24 = x24 as usize;
    regs.preserved.x25 = x25 as usize;
    regs.preserved.x26 = x26 as usize;
    regs.preserved.x27 = x27 as usize;
    regs.preserved.x28 = x28 as usize;
    regs.preserved.x29 = x29 as usize;
    regs.preserved.x30 = x30 as usize;
    regs.iret.sp_el0 = frame.sp as usize;
    regs.iret.elr_el1 = frame.pc as usize;
    // Preserve EL0 mode bits while restoring NZCV condition flags (bits 28..31).
    let nzcv_mask: usize = 0xf000_0000;
    regs.iret.spsr_el1 = (regs.iret.spsr_el1 & !nzcv_mask) | ((frame.pstate as usize) & nzcv_mask);
    Ok(x0 as usize)
}

#[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
pub(super) fn linux_rt_sigreturn(_token: &mut CleanLockToken) -> LinuxResult {
    Err(LinuxErrno::ENOSYS)
}
