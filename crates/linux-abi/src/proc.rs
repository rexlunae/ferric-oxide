//! Linux process, thread, signal, resource-limit, `prctl`, and `ioctl` ABI
//! definitions for `x86_64` and `aarch64`.
//!
//! Reference: published Linux `clone(2)`, `wait4(2)`, `rt_sigaction(2)`,
//! `rt_sigreturn(2)`, `sigaltstack(2)`, `prlimit64(2)`, `prctl(2)`, and
//! `ioctl(2)` manual pages, System V AMD64 ABI, and AAPCS64.

use bitflags::bitflags;

/// Number of Linux signals (`1..=64`).
pub const NSIG: usize = 64;

/// Standard Linux signal numbers.
pub mod sig {
    /// Hangup (`SIGHUP`).
    pub const SIGHUP: u32 = 1;
    /// Interrupt (`SIGINT`).
    pub const SIGINT: u32 = 2;
    /// Quit (`SIGQUIT`).
    pub const SIGQUIT: u32 = 3;
    /// Illegal instruction (`SIGILL`).
    pub const SIGILL: u32 = 4;
    /// Trace/breakpoint trap (`SIGTRAP`).
    pub const SIGTRAP: u32 = 5;
    /// Abort (`SIGABRT`).
    pub const SIGABRT: u32 = 6;
    /// Bus error (`SIGBUS`).
    pub const SIGBUS: u32 = 7;
    /// Floating-point exception (`SIGFPE`).
    pub const SIGFPE: u32 = 8;
    /// Kill, uncatchable (`SIGKILL`).
    pub const SIGKILL: u32 = 9;
    /// User-defined signal 1 (`SIGUSR1`).
    pub const SIGUSR1: u32 = 10;
    /// Invalid memory reference (`SIGSEGV`).
    pub const SIGSEGV: u32 = 11;
    /// User-defined signal 2 (`SIGUSR2`).
    pub const SIGUSR2: u32 = 12;
    /// Broken pipe (`SIGPIPE`).
    pub const SIGPIPE: u32 = 13;
    /// Alarm clock (`SIGALRM`).
    pub const SIGALRM: u32 = 14;
    /// Termination (`SIGTERM`).
    pub const SIGTERM: u32 = 15;
    /// Child stopped or terminated (`SIGCHLD`).
    pub const SIGCHLD: u32 = 17;
    /// Continue if stopped (`SIGCONT`).
    pub const SIGCONT: u32 = 18;
    /// Stop, uncatchable (`SIGSTOP`).
    pub const SIGSTOP: u32 = 19;
    /// Terminal stop (`SIGTSTP`).
    pub const SIGTSTP: u32 = 20;
    /// Terminal input for background process (`SIGTTIN`).
    pub const SIGTTIN: u32 = 21;
    /// Terminal output for background process (`SIGTTOU`).
    pub const SIGTTOU: u32 = 22;
    /// Urgent socket condition (`SIGURG`).
    pub const SIGURG: u32 = 23;
    /// Window resize (`SIGWINCH`).
    pub const SIGWINCH: u32 = 28;
}

/// Default signal action (`SIG_DFL`).
pub const SIG_DFL: u64 = 0;
/// Ignore signal action (`SIG_IGN`).
pub const SIG_IGN: u64 = 1;

/// `rt_sigprocmask(2)` `how` value: add set to blocked mask (`SIG_BLOCK`).
pub const SIG_BLOCK: usize = 0;
/// `rt_sigprocmask(2)` `how` value: remove set from blocked mask (`SIG_UNBLOCK`).
pub const SIG_UNBLOCK: usize = 1;
/// `rt_sigprocmask(2)` `how` value: replace blocked mask (`SIG_SETMASK`).
pub const SIG_SETMASK: usize = 2;

/// Signal mask bitmask for uncatchable/unblockable signals (`SIGKILL | SIGSTOP`).
pub const UNBLOCKABLE_SIGMASK: u64 = (1u64 << (sig::SIGKILL - 1)) | (1u64 << (sig::SIGSTOP - 1));

/// `sa_flags`: pass `siginfo_t` and `ucontext_t` to handler (`SA_SIGINFO`).
pub const SA_SIGINFO: u64 = 0x0000_0004;
/// `sa_flags`: deliver on `sigaltstack` (`SA_ONSTACK`).
pub const SA_ONSTACK: u64 = 0x0800_0000;
/// `sa_flags`: restart interrupted syscalls (`SA_RESTART`).
pub const SA_RESTART: u64 = 0x1000_0000;
/// `sa_flags`: do not block signal during handler execution (`SA_NODEFER`).
pub const SA_NODEFER: u64 = 0x4000_0000;
/// `sa_flags`: reset handler to `SIG_DFL` on entry (`SA_RESETHAND`).
pub const SA_RESETHAND: u64 = 0x8000_0000;
/// `sa_flags`: `sa_restorer` field is valid (`SA_RESTORER`).
pub const SA_RESTORER: u64 = 0x0400_0000;

/// `sigaltstack(2)` flag: currently executing on the alternate stack.
pub const SS_ONSTACK: i32 = 1;
/// `sigaltstack(2)` flag: alternate signal stack is disabled.
pub const SS_DISABLE: i32 = 2;
/// Minimum alternate signal stack size (`MINSIGSTKSZ`).
pub const MINSIGSTKSZ: usize = 2048;

/// Returns `true` when `signum`'s default Linux action is to ignore the signal.
#[inline]
pub const fn signal_default_ignores(signum: u32) -> bool {
    matches!(
        signum,
        sig::SIGCHLD | sig::SIGCONT | sig::SIGURG | sig::SIGWINCH
    )
}

/// Returns `true` when `signum`'s default Linux action is to stop the process
/// (`SIGSTOP`, `SIGTSTP`, `SIGTTIN`, `SIGTTOU`).
#[inline]
pub const fn signal_default_stops(signum: u32) -> bool {
    matches!(
        signum,
        sig::SIGSTOP | sig::SIGTSTP | sig::SIGTTIN | sig::SIGTTOU
    )
}

/// Converts a 1-based signal number (`1..=64`) to its bit in a 64-bit mask.
#[inline]
pub const fn sig_bit(signum: u32) -> Option<u64> {
    if signum == 0 || signum as usize > NSIG {
        None
    } else {
        let Some(shift) = signum.checked_sub(1) else {
            return None;
        };
        1u64.checked_shl(shift)
    }
}

/// Linux `struct sigaction` kernel ABI layout (`rt_sigaction(2)`, 32 bytes on
/// both `x86_64` and `aarch64`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(C)]
pub struct KernelSigaction {
    /// Handler function pointer (`SIG_DFL`, `SIG_IGN`, or user address).
    pub sa_handler: u64,
    /// Action flags (`SA_*`).
    pub sa_flags: u64,
    /// Restorer trampoline address (invokes `rt_sigreturn`).
    pub sa_restorer: u64,
    /// Additional signals blocked while handler runs.
    pub sa_mask: u64,
}

impl KernelSigaction {
    /// Wire size of `KernelSigaction` in bytes.
    pub const SIZE: usize = 32;

    /// Serializes this `KernelSigaction` into 32 native-endian bytes.
    pub fn to_bytes(&self) -> [u8; Self::SIZE] {
        let mut out = [0u8; Self::SIZE];
        if let Some(s) = out.get_mut(0..8) {
            s.copy_from_slice(&self.sa_handler.to_ne_bytes());
        }
        if let Some(s) = out.get_mut(8..16) {
            s.copy_from_slice(&self.sa_flags.to_ne_bytes());
        }
        if let Some(s) = out.get_mut(16..24) {
            s.copy_from_slice(&self.sa_restorer.to_ne_bytes());
        }
        if let Some(s) = out.get_mut(24..32) {
            s.copy_from_slice(&self.sa_mask.to_ne_bytes());
        }
        out
    }

    /// Decodes a `KernelSigaction` from 32 native-endian bytes.
    pub fn from_bytes(bytes: &[u8; Self::SIZE]) -> Self {
        let read = |off: usize| -> u64 {
            bytes
                .get(off..off.saturating_add(8))
                .and_then(|s| s.try_into().ok())
                .map_or(0, u64::from_ne_bytes)
        };
        Self {
            sa_handler: read(0),
            sa_flags: read(8),
            sa_restorer: read(16),
            sa_mask: read(24),
        }
    }
}

/// Linux `stack_t` layout (24 bytes on 64-bit targets).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(C)]
pub struct StackT {
    /// Base address of alternate signal stack.
    pub ss_sp: u64,
    /// Flags (`SS_DISABLE`, `SS_ONSTACK`).
    pub ss_flags: i32,
    /// Structure padding.
    pub _pad: u32,
    /// Size of alternate signal stack in bytes.
    pub ss_size: u64,
}

impl Default for StackT {
    fn default() -> Self {
        Self {
            ss_sp: 0,
            ss_flags: SS_DISABLE,
            _pad: 0,
            ss_size: 0,
        }
    }
}

impl StackT {
    /// Wire size of `StackT` in bytes.
    pub const SIZE: usize = 24;

    /// Serializes this `StackT` into 24 native-endian bytes.
    pub fn to_bytes(&self) -> [u8; Self::SIZE] {
        let mut out = [0u8; Self::SIZE];
        if let Some(s) = out.get_mut(0..8) {
            s.copy_from_slice(&self.ss_sp.to_ne_bytes());
        }
        if let Some(s) = out.get_mut(8..12) {
            s.copy_from_slice(&self.ss_flags.to_ne_bytes());
        }
        if let Some(s) = out.get_mut(16..24) {
            s.copy_from_slice(&self.ss_size.to_ne_bytes());
        }
        out
    }

    /// Decodes a `StackT` from 24 native-endian bytes.
    pub fn from_bytes(bytes: &[u8; Self::SIZE]) -> Self {
        let ss_sp = bytes
            .get(0..8)
            .and_then(|s| s.try_into().ok())
            .map_or(0, u64::from_ne_bytes);
        let ss_flags = bytes
            .get(8..12)
            .and_then(|s| s.try_into().ok())
            .map_or(SS_DISABLE, i32::from_ne_bytes);
        let ss_size = bytes
            .get(16..24)
            .and_then(|s| s.try_into().ok())
            .map_or(0, u64::from_ne_bytes);
        Self {
            ss_sp,
            ss_flags,
            _pad: 0,
            ss_size,
        }
    }
}

/// Architecture-independent snapshot of the Linux `x86_64` `rt_sigframe`
/// saved on the user stack during signal delivery and restored by
/// `rt_sigreturn(2)`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct X86_64RtSigFrame {
    /// Return address pushed at `rsp` (`sa_restorer`).
    pub pretcode: u64,
    /// Signal number stored in `siginfo.si_signo`.
    pub si_signo: i32,
    /// Sender PID stored in `siginfo._sifields._kill.si_pid`.
    pub si_pid: i32,
    /// Saved `r8` through `r15`, `rdi`, `rsi`, `rbp`, `rbx`, `rdx`, `rax`,
    /// `rcx`, `rsp`, `rip`, `eflags`.
    pub r8: u64,
    /// Saved `r9`.
    pub r9: u64,
    /// Saved `r10`.
    pub r10: u64,
    /// Saved `r11`.
    pub r11: u64,
    /// Saved `r12`.
    pub r12: u64,
    /// Saved `r13`.
    pub r13: u64,
    /// Saved `r14`.
    pub r14: u64,
    /// Saved `r15`.
    pub r15: u64,
    /// Saved `rdi`.
    pub rdi: u64,
    /// Saved `rsi`.
    pub rsi: u64,
    /// Saved `rbp`.
    pub rbp: u64,
    /// Saved `rbx`.
    pub rbx: u64,
    /// Saved `rdx`.
    pub rdx: u64,
    /// Saved `rax`.
    pub rax: u64,
    /// Saved `rcx`.
    pub rcx: u64,
    /// Saved `rsp`.
    pub rsp: u64,
    /// Saved `rip`.
    pub rip: u64,
    /// Saved `eflags`.
    pub eflags: u64,
    /// Saved signal mask (`uc_sigmask`).
    pub oldmask: u64,
    /// Saved alternate stack (`uc_stack`).
    pub uc_stack: StackT,
    /// User-space address of the 512-byte `_fpstate` area (`uc_mcontext.fpstate`).
    pub fpstate_ptr: u64,
    /// Saved 512-byte legacy x87/SSE `FXSAVE` state (`struct _fpstate`).
    pub fpstate: [u8; 512],
}

impl Default for X86_64RtSigFrame {
    fn default() -> Self {
        Self {
            pretcode: 0,
            si_signo: 0,
            si_pid: 0,
            r8: 0,
            r9: 0,
            r10: 0,
            r11: 0,
            r12: 0,
            r13: 0,
            r14: 0,
            r15: 0,
            rdi: 0,
            rsi: 0,
            rbp: 0,
            rbx: 0,
            rdx: 0,
            rax: 0,
            rcx: 0,
            rsp: 0,
            rip: 0,
            eflags: 0,
            oldmask: 0,
            uc_stack: StackT::default(),
            fpstate_ptr: 0,
            fpstate: [0u8; 512],
        }
    }
}

impl X86_64RtSigFrame {
    /// Total byte size of the encoded `x86_64` `rt_sigframe` (952 bytes:
    /// 8-byte `pretcode`, 128-byte `siginfo_t`, 304-byte `ucontext_t`, and
    /// 512-byte `_fpstate`).
    pub const SIZE: usize = 8 + 128 + 304 + 512;
    /// Byte offset of `siginfo_t` from the start of the frame.
    pub const SIGINFO_OFF: usize = 8;
    /// Byte offset of `ucontext_t` from the start of the frame.
    pub const UCONTEXT_OFF: usize = 136;
    /// Byte offset of `uc_mcontext` (`struct sigcontext`) within `ucontext_t`.
    pub const MCONTEXT_OFF: usize = 40;
    /// Byte offset of `uc_sigmask` within `ucontext_t`.
    pub const SIGMASK_OFF: usize = 296;
    /// Byte offset of the 512-byte `_fpstate` (`FXSAVE`) area from `frame_base`
    /// (16-byte aligned when `frame_base` is `16*k + 8`).
    pub const FPSTATE_OFF: usize = 440;

    /// Encodes the `x86_64` `rt_sigframe` into native-endian bytes.
    pub fn to_bytes(&self) -> [u8; Self::SIZE] {
        const UC: usize = X86_64RtSigFrame::UCONTEXT_OFF;
        const MC: usize = UC + X86_64RtSigFrame::MCONTEXT_OFF;
        let mut out = [0u8; Self::SIZE];
        let put = |buf: &mut [u8], off: usize, src: &[u8]| {
            if let Some(s) = buf.get_mut(off..off.saturating_add(src.len())) {
                s.copy_from_slice(src);
            }
        };

        put(&mut out, 0, &self.pretcode.to_ne_bytes());
        put(&mut out, Self::SIGINFO_OFF, &self.si_signo.to_ne_bytes());
        put(&mut out, Self::SIGINFO_OFF + 16, &self.si_pid.to_ne_bytes());
        put(&mut out, UC + 16, &self.uc_stack.to_bytes());
        let regs = [
            self.r8,
            self.r9,
            self.r10,
            self.r11,
            self.r12,
            self.r13,
            self.r14,
            self.r15,
            self.rdi,
            self.rsi,
            self.rbp,
            self.rbx,
            self.rdx,
            self.rax,
            self.rcx,
            self.rsp,
            self.rip,
            self.eflags,
        ];
        for (i, &v) in regs.iter().enumerate() {
            put(
                &mut out,
                MC.saturating_add(i.saturating_mul(8)),
                &v.to_ne_bytes(),
            );
        }
        put(&mut out, MC + 168, &self.oldmask.to_ne_bytes());
        put(&mut out, MC + 184, &self.fpstate_ptr.to_ne_bytes());
        put(
            &mut out,
            UC + Self::SIGMASK_OFF,
            &self.oldmask.to_ne_bytes(),
        );
        put(&mut out, Self::FPSTATE_OFF, &self.fpstate);
        out
    }

    /// Decodes the `x86_64` `rt_sigframe` from the bytes beginning at `pretcode`
    /// (i.e. `rsp - 8` at `rt_sigreturn` entry).
    pub fn from_bytes(bytes: &[u8; Self::SIZE]) -> Self {
        const UC: usize = X86_64RtSigFrame::UCONTEXT_OFF;
        const MC: usize = UC + X86_64RtSigFrame::MCONTEXT_OFF;
        let get_u64 = |off: usize| -> u64 {
            bytes
                .get(off..off.saturating_add(8))
                .and_then(|s| s.try_into().ok())
                .map_or(0, u64::from_ne_bytes)
        };
        let get_i32 = |off: usize| -> i32 {
            bytes
                .get(off..off.saturating_add(4))
                .and_then(|s| s.try_into().ok())
                .map_or(0, i32::from_ne_bytes)
        };
        let stack_bytes: [u8; StackT::SIZE] = bytes
            .get(UC + 16..UC + 16 + StackT::SIZE)
            .and_then(|s| s.try_into().ok())
            .unwrap_or([0; StackT::SIZE]);
        let mut fpstate = [0u8; 512];
        if let Some(src) = bytes.get(Self::FPSTATE_OFF..Self::FPSTATE_OFF + 512) {
            fpstate.copy_from_slice(src);
        }
        Self {
            pretcode: get_u64(0),
            si_signo: get_i32(Self::SIGINFO_OFF),
            si_pid: get_i32(Self::SIGINFO_OFF + 16),
            r8: get_u64(MC),
            r9: get_u64(MC + 8),
            r10: get_u64(MC + 16),
            r11: get_u64(MC + 24),
            r12: get_u64(MC + 32),
            r13: get_u64(MC + 40),
            r14: get_u64(MC + 48),
            r15: get_u64(MC + 56),
            rdi: get_u64(MC + 64),
            rsi: get_u64(MC + 72),
            rbp: get_u64(MC + 80),
            rbx: get_u64(MC + 88),
            rdx: get_u64(MC + 96),
            rax: get_u64(MC + 104),
            rcx: get_u64(MC + 112),
            rsp: get_u64(MC + 120),
            rip: get_u64(MC + 128),
            eflags: get_u64(MC + 136),
            oldmask: get_u64(UC + Self::SIGMASK_OFF),
            uc_stack: StackT::from_bytes(&stack_bytes),
            fpstate_ptr: get_u64(MC + 184),
            fpstate,
        }
    }
}

/// Architecture-independent snapshot of the Linux `aarch64` `rt_sigframe`
/// saved on the user stack during signal delivery and restored by
/// `rt_sigreturn(2)`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Aarch64RtSigFrame {
    /// Signal number stored in `siginfo.si_signo`.
    pub si_signo: i32,
    /// Sender PID stored in `siginfo._sifields._kill.si_pid`.
    pub si_pid: i32,
    /// Saved `x0..=x30`.
    pub regs: [u64; 31],
    /// Saved `sp`.
    pub sp: u64,
    /// Saved `pc` (`elr_el1`).
    pub pc: u64,
    /// Saved `pstate` (`spsr_el1`).
    pub pstate: u64,
    /// Saved signal mask (`uc_sigmask`).
    pub oldmask: u64,
    /// Saved alternate stack (`uc_stack`).
    pub uc_stack: StackT,
    /// Saved `FPSR` status register (`fpsimd_context.fpsr`).
    pub fpsr: u32,
    /// Saved `FPCR` control register (`fpsimd_context.fpcr`).
    pub fpcr: u32,
    /// Saved NEON/FP vector registers `v0..=v31` (`fpsimd_context.vregs`).
    pub vregs: [u128; 32],
}

impl Aarch64RtSigFrame {
    /// Linux `FPSIMD_MAGIC` (`0x46508001`) header tag in `uc_mcontext.__reserved`.
    pub const FPSIMD_MAGIC: u32 = 0x4650_8001;
    /// Byte size of `struct fpsimd_context` (`head(8) + fpsr(4) + fpcr(4) + vregs(512)`).
    pub const FPSIMD_SIZE: u32 = 528;
    /// Byte offset of `uc_mcontext.__reserved` from `sp` (16-byte aligned).
    pub const FPSIMD_OFF: usize = 592;
    /// Total byte size (16-byte aligned): 128-byte `siginfo_t` + 464-byte
    /// `ucontext_t` prefix + 528-byte `fpsimd_context` + 16-byte terminator =
    /// 1136 bytes.
    pub const SIZE: usize = 592 + 528 + 16;
    /// Byte offset of `siginfo_t` from `sp`.
    pub const SIGINFO_OFF: usize = 0;
    /// Byte offset of `ucontext_t` from `sp`.
    pub const UCONTEXT_OFF: usize = 128;
    /// Byte offset of `uc_sigmask` within `ucontext_t`.
    pub const SIGMASK_OFF: usize = 40;
    /// Byte offset of `uc_mcontext` (`struct sigcontext`) within `ucontext_t`.
    pub const MCONTEXT_OFF: usize = 176;

    /// Encodes this `aarch64` `rt_sigframe` into native-endian bytes.
    pub fn to_bytes(&self) -> [u8; Self::SIZE] {
        const UC: usize = Aarch64RtSigFrame::UCONTEXT_OFF;
        const MC: usize = UC + Aarch64RtSigFrame::MCONTEXT_OFF;
        const FP: usize = Aarch64RtSigFrame::FPSIMD_OFF;
        let mut out = [0u8; Self::SIZE];
        let put = |buf: &mut [u8], off: usize, src: &[u8]| {
            if let Some(s) = buf.get_mut(off..off.saturating_add(src.len())) {
                s.copy_from_slice(src);
            }
        };

        put(&mut out, Self::SIGINFO_OFF, &self.si_signo.to_ne_bytes());
        put(&mut out, Self::SIGINFO_OFF + 16, &self.si_pid.to_ne_bytes());
        put(&mut out, UC + 16, &self.uc_stack.to_bytes());
        put(
            &mut out,
            UC + Self::SIGMASK_OFF,
            &self.oldmask.to_ne_bytes(),
        );
        for (i, &r) in self.regs.iter().enumerate() {
            put(
                &mut out,
                MC.saturating_add(8).saturating_add(i.saturating_mul(8)),
                &r.to_ne_bytes(),
            );
        }
        put(&mut out, MC + 256, &self.sp.to_ne_bytes());
        put(&mut out, MC + 264, &self.pc.to_ne_bytes());
        put(&mut out, MC + 272, &self.pstate.to_ne_bytes());
        // `struct fpsimd_context` inside `uc_mcontext.__reserved`.
        put(&mut out, FP, &Self::FPSIMD_MAGIC.to_ne_bytes());
        put(&mut out, FP + 4, &Self::FPSIMD_SIZE.to_ne_bytes());
        put(&mut out, FP + 8, &self.fpsr.to_ne_bytes());
        put(&mut out, FP + 12, &self.fpcr.to_ne_bytes());
        for (i, &v) in self.vregs.iter().enumerate() {
            put(
                &mut out,
                FP.saturating_add(16).saturating_add(i.saturating_mul(16)),
                &v.to_ne_bytes(),
            );
        }
        out
    }

    /// Decodes an `aarch64` `rt_sigframe` from the bytes at `sp`.
    pub fn from_bytes(bytes: &[u8; Self::SIZE]) -> Self {
        const UC: usize = Aarch64RtSigFrame::UCONTEXT_OFF;
        const MC: usize = UC + Aarch64RtSigFrame::MCONTEXT_OFF;
        const FP: usize = Aarch64RtSigFrame::FPSIMD_OFF;
        let get_u64 = |off: usize| -> u64 {
            bytes
                .get(off..off.saturating_add(8))
                .and_then(|s| s.try_into().ok())
                .map_or(0, u64::from_ne_bytes)
        };
        let get_u32 = |off: usize| -> u32 {
            bytes
                .get(off..off.saturating_add(4))
                .and_then(|s| s.try_into().ok())
                .map_or(0, u32::from_ne_bytes)
        };
        let get_i32 = |off: usize| -> i32 {
            bytes
                .get(off..off.saturating_add(4))
                .and_then(|s| s.try_into().ok())
                .map_or(0, i32::from_ne_bytes)
        };
        let stack_bytes: [u8; StackT::SIZE] = bytes
            .get(UC + 16..UC + 16 + StackT::SIZE)
            .and_then(|s| s.try_into().ok())
            .unwrap_or([0; StackT::SIZE]);
        let mut regs = [0u64; 31];
        for (i, slot) in regs.iter_mut().enumerate() {
            *slot = get_u64(MC.saturating_add(8).saturating_add(i.saturating_mul(8)));
        }
        let mut vregs = [0u128; 32];
        let (fpsr, fpcr) =
            if get_u32(FP) == Self::FPSIMD_MAGIC && get_u32(FP + 4) == Self::FPSIMD_SIZE {
                for (i, slot) in vregs.iter_mut().enumerate() {
                    let off = FP.saturating_add(16).saturating_add(i.saturating_mul(16));
                    *slot = bytes
                        .get(off..off.saturating_add(16))
                        .and_then(|s| s.try_into().ok())
                        .map_or(0, u128::from_ne_bytes);
                }
                (get_u32(FP + 8), get_u32(FP + 12))
            } else {
                (0, 0)
            };
        Self {
            si_signo: get_i32(Self::SIGINFO_OFF),
            si_pid: get_i32(Self::SIGINFO_OFF + 16),
            regs,
            sp: get_u64(MC + 256),
            pc: get_u64(MC + 264),
            pstate: get_u64(MC + 272),
            oldmask: get_u64(UC + Self::SIGMASK_OFF),
            uc_stack: StackT::from_bytes(&stack_bytes),
            fpsr,
            fpcr,
            vregs,
        }
    }
}

bitflags! {
    /// Linux `clone(2)` / `clone3(2)` flags.
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub struct CloneFlags: u64 {
        /// Share virtual memory space.
        const VM = 0x0000_0100;
        /// Share filesystem info (cwd/umask/root).
        const FS = 0x0000_0200;
        /// Share file descriptor table.
        const FILES = 0x0000_0400;
        /// Share signal dispositions.
        const SIGHAND = 0x0000_0800;
        /// Suspend parent until child exits or execs.
        const VFORK = 0x0000_4000;
        /// Same parent as caller.
        const PARENT = 0x0000_8000;
        /// Same thread group as caller.
        const THREAD = 0x0001_0000;
        /// Share System V semaphore undo values.
        const SYSVSEM = 0x0004_0000;
        /// Set TLS pointer for child.
        const SETTLS = 0x0008_0000;
        /// Store child TID at `parent_tid` in parent memory.
        const PARENT_SETTID = 0x0010_0000;
        /// Clear child TID and futex-wake on child exit.
        const CHILD_CLEARTID = 0x0020_0000;
        /// Store child TID at `child_tid` in child memory.
        const CHILD_SETTID = 0x0100_0000;
        /// Create a pidfd (unsupported until L4).
        const PIDFD = 0x0000_1000;
    }
}

/// Mask of the low 8 exit-signal bits in `clone(2)` flags (`CSIGNAL`).
pub const CSIGNAL: u64 = 0x0000_00ff;

/// Linux `clone3(2)` `struct clone_args` prefix (64 bytes minimum).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(C)]
pub struct CloneArgs {
    /// `CLONE_*` flags.
    pub flags: u64,
    /// Pointer to store pidfd (`CLONE_PIDFD`).
    pub pidfd: u64,
    /// Pointer to store/clear child TID in child memory.
    pub child_tid: u64,
    /// Pointer to store child TID in parent memory.
    pub parent_tid: u64,
    /// Exit signal sent to parent.
    pub exit_signal: u64,
    /// Lowest address of child stack.
    pub stack: u64,
    /// Size of child stack in bytes.
    pub stack_size: u64,
    /// Child TLS descriptor (`CLONE_SETTLS`).
    pub tls: u64,
}

impl CloneArgs {
    /// Minimum valid `clone_args` byte size (version 0).
    pub const MIN_SIZE: usize = 64;

    /// Decodes a `CloneArgs` prefix from 64 native-endian bytes.
    pub fn from_bytes(bytes: &[u8; Self::MIN_SIZE]) -> Self {
        let get = |off: usize| -> u64 {
            bytes
                .get(off..off.saturating_add(8))
                .and_then(|s| s.try_into().ok())
                .map_or(0, u64::from_ne_bytes)
        };
        Self {
            flags: get(0),
            pidfd: get(8),
            child_tid: get(16),
            parent_tid: get(24),
            exit_signal: get(32),
            stack: get(40),
            stack_size: get(48),
            tls: get(56),
        }
    }
}

/// Linux `wait4(2)` options.
pub mod wait_flags {
    /// Return immediately if no child has exited (`WNOHANG`).
    pub const WNOHANG: u32 = 1;
    /// Also return if a child has stopped (`WUNTRACED`).
    pub const WUNTRACED: u32 = 2;
    /// Also return if a stopped child has been resumed (`WCONTINUED`).
    pub const WCONTINUED: u32 = 8;
}

/// Linux `struct rlimit64` (16 bytes).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(C)]
pub struct Rlimit64 {
    /// Soft limit.
    pub rlim_cur: u64,
    /// Hard limit (ceiling for `rlim_cur`).
    pub rlim_max: u64,
}

impl Rlimit64 {
    /// Wire size of `Rlimit64` in bytes.
    pub const SIZE: usize = 16;
    /// Unlimited resource limit sentinel (`RLIM64_INFINITY`).
    pub const INFINITY: u64 = u64::MAX;

    /// Serializes this `Rlimit64` into 16 native-endian bytes.
    pub fn to_bytes(&self) -> [u8; Self::SIZE] {
        let mut out = [0u8; Self::SIZE];
        if let Some(s) = out.get_mut(0..8) {
            s.copy_from_slice(&self.rlim_cur.to_ne_bytes());
        }
        if let Some(s) = out.get_mut(8..16) {
            s.copy_from_slice(&self.rlim_max.to_ne_bytes());
        }
        out
    }

    /// Decodes an `Rlimit64` from 16 native-endian bytes.
    pub fn from_bytes(bytes: &[u8; Self::SIZE]) -> Self {
        let rlim_cur = bytes
            .get(0..8)
            .and_then(|s| s.try_into().ok())
            .map_or(0, u64::from_ne_bytes);
        let rlim_max = bytes
            .get(8..16)
            .and_then(|s| s.try_into().ok())
            .map_or(0, u64::from_ne_bytes);
        Self { rlim_cur, rlim_max }
    }
}

/// Linux `RLIMIT_*` resource identifiers.
pub mod rlimit {
    /// CPU time in seconds (`RLIMIT_CPU`).
    pub const CPU: u32 = 0;
    /// Maximum file size (`RLIMIT_FSIZE`).
    pub const FSIZE: u32 = 1;
    /// Maximum data segment size (`RLIMIT_DATA`).
    pub const DATA: u32 = 2;
    /// Maximum stack size (`RLIMIT_STACK`).
    pub const STACK: u32 = 3;
    /// Maximum core file size (`RLIMIT_CORE`).
    pub const CORE: u32 = 4;
    /// Maximum resident set size (`RLIMIT_RSS`).
    pub const RSS: u32 = 5;
    /// Maximum number of processes (`RLIMIT_NPROC`).
    pub const NPROC: u32 = 6;
    /// Maximum number of open file descriptors (`RLIMIT_NOFILE`).
    pub const NOFILE: u32 = 7;
    /// Maximum locked-in-memory address space (`RLIMIT_MEMLOCK`).
    pub const MEMLOCK: u32 = 8;
    /// Maximum virtual address space (`RLIMIT_AS`).
    pub const AS: u32 = 9;
    /// Maximum number of file locks (`RLIMIT_LOCKS`).
    pub const LOCKS: u32 = 10;
    /// Maximum pending signals (`RLIMIT_SIGPENDING`).
    pub const SIGPENDING: u32 = 11;
    /// Maximum POSIX message queue bytes (`RLIMIT_MSGQUEUE`).
    pub const MSGQUEUE: u32 = 12;
    /// Maximum nice ceiling (`RLIMIT_NICE`).
    pub const NICE: u32 = 13;
    /// Maximum real-time priority (`RLIMIT_RTPRIO`).
    pub const RTPRIO: u32 = 14;
    /// Maximum real-time CPU time (`RLIMIT_RTTIME`).
    pub const RTTIME: u32 = 15;
    /// Number of Linux resource limits (`RLIM_NLIMITS`).
    pub const NLIMITS: u32 = 16;
}

/// Linux `prctl(2)` option codes.
pub mod prctl {
    /// Set parent-death signal (`PR_SET_PDEATHSIG`).
    pub const PR_SET_PDEATHSIG: usize = 1;
    /// Get parent-death signal (`PR_GET_PDEATHSIG`).
    pub const PR_GET_PDEATHSIG: usize = 2;
    /// Get dumpable state (`PR_GET_DUMPABLE`).
    pub const PR_GET_DUMPABLE: usize = 3;
    /// Set dumpable state (`PR_SET_DUMPABLE`).
    pub const PR_SET_DUMPABLE: usize = 4;
    /// Set thread name (up to 16 bytes including NUL) (`PR_SET_NAME`).
    pub const PR_SET_NAME: usize = 15;
    /// Get thread name (`PR_GET_NAME`).
    pub const PR_GET_NAME: usize = 16;
    /// Set `no_new_privs` bit (`PR_SET_NO_NEW_PRIVS`).
    pub const PR_SET_NO_NEW_PRIVS: usize = 38;
    /// Get `no_new_privs` bit (`PR_GET_NO_NEW_PRIVS`).
    pub const PR_GET_NO_NEW_PRIVS: usize = 39;
}

/// Common Linux `ioctl(2)` request numbers (`x86_64` and `aarch64`).
pub mod ioctl {
    /// Get serial/TTY attributes (`TCGETS`).
    pub const TCGETS: usize = 0x5401;
    /// Get terminal foreground process group (`TIOCGPGRP`).
    pub const TIOCGPGRP: usize = 0x540F;
    /// Get terminal window size (`TIOCGWINSZ`).
    pub const TIOCGWINSZ: usize = 0x5413;
    /// Set non-blocking I/O (`FIONBIO`).
    pub const FIONBIO: usize = 0x5421;
    /// Clear close-on-exec flag (`FIONCLEX`).
    pub const FIONCLEX: usize = 0x5450;
    /// Set close-on-exec flag (`FIOCLEX`).
    pub const FIOCLEX: usize = 0x5451;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sigaction_and_stack_round_trip() {
        let sa = KernelSigaction {
            sa_handler: 0x401000,
            sa_flags: SA_SIGINFO | SA_RESTORER,
            sa_restorer: 0x402000,
            sa_mask: 0x00ff,
        };
        assert_eq!(KernelSigaction::from_bytes(&sa.to_bytes()), sa);

        let st = StackT {
            ss_sp: 0x7000_1000,
            ss_flags: 0,
            _pad: 0,
            ss_size: 16384,
        };
        assert_eq!(StackT::from_bytes(&st.to_bytes()), st);
    }

    #[test]
    fn rt_sigframes_round_trip_on_both_architectures() {
        let mut fpstate = [0u8; 512];
        fpstate[0] = 0x7f;
        fpstate[1] = 0x03;
        fpstate[24] = 0x80;
        fpstate[25] = 0x1f;
        fpstate[160] = 0xde;
        fpstate[161] = 0xad;
        let xframe = X86_64RtSigFrame {
            pretcode: 0x401234,
            si_signo: sig::SIGUSR1 as i32,
            si_pid: 42,
            rax: 1,
            rbx: 2,
            rcx: 3,
            rdx: 4,
            rsi: 5,
            rdi: 6,
            rbp: 7,
            rsp: 0x7fff_0000,
            r8: 8,
            r9: 9,
            r10: 10,
            r11: 11,
            r12: 12,
            r13: 13,
            r14: 14,
            r15: 15,
            rip: 0x400500,
            eflags: 0x202,
            oldmask: 0x1234,
            uc_stack: StackT::default(),
            fpstate_ptr: 0x7fff_01b8,
            fpstate,
        };
        assert_eq!(X86_64RtSigFrame::from_bytes(&xframe.to_bytes()), xframe);

        let mut aframe = Aarch64RtSigFrame {
            si_signo: sig::SIGUSR2 as i32,
            si_pid: 99,
            regs: [0; 31],
            sp: 0x7fff_1000,
            pc: 0x400800,
            pstate: 0x6000_0000,
            oldmask: 0x5678,
            uc_stack: StackT::default(),
            fpsr: 0x0000_0010,
            fpcr: 0x0400_0000,
            vregs: [0; 32],
        };
        for (i, r) in aframe.regs.iter_mut().enumerate() {
            *r = (i as u64).wrapping_mul(17);
        }
        for (i, v) in aframe.vregs.iter_mut().enumerate() {
            *v = ((i as u128) << 64) | 0xdead_beef_cafe_0000u128 | (i as u128);
        }
        assert_eq!(Aarch64RtSigFrame::from_bytes(&aframe.to_bytes()), aframe);
    }

    #[test]
    fn rlimit_and_clone_args_decode_cleanly() {
        let rl = Rlimit64 {
            rlim_cur: 1024,
            rlim_max: Rlimit64::INFINITY,
        };
        assert_eq!(Rlimit64::from_bytes(&rl.to_bytes()), rl);
        assert!(signal_default_ignores(sig::SIGCHLD));
        assert!(!signal_default_ignores(sig::SIGTERM));
        assert!(signal_default_stops(sig::SIGSTOP));
        assert!(signal_default_stops(sig::SIGTSTP));
        assert!(!signal_default_stops(sig::SIGTERM));
        assert_eq!(sig_bit(0), None);
        assert_eq!(sig_bit(65), None);
        assert_eq!(sig_bit(sig::SIGUSR1), Some(1u64 << 9));
    }
}
