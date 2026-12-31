use core::{
    hint,
    ptr::NonNull,
    slice,
    sync::atomic::{AtomicBool, Ordering},
};

use crate::{
    arch::interrupt,
    context::{self, context::Kstack, switch::SwitchResult, wakeup_context},
    memory::{PhysicalAddress, RmmA, RmmArch},
    profiling, scheme,
    sync::CleanLockToken,
};

#[cfg(all(target_arch = "x86_64", feature = "numa"))]
use crate::numa;

pub mod memory;

#[repr(C, packed(8))]
pub(crate) struct KernelArgs {
    kernel_base: u64,
    kernel_size: u64,

    stack_base: u64,
    stack_size: u64,

    env_base: u64,
    env_size: u64,

    /// The base pointer to the saved RSDP or device tree blob.
    ///
    /// On x86 this field can be NULL, and if so, the system has not booted
    /// with UEFI or in some other way retrieved the RSDPs. The kernel or a
    /// userspace driver will thus try searching the BIOS memory instead. On
    /// UEFI systems, searching is not guaranteed to actually work though.
    /// On other architectures this field must always contain a pointer to
    /// either an RSDP or device tree blob.
    pub(crate) hwdesc_base: u64,
    pub(crate) hwdesc_size: u64,

    areas_base: u64,
    areas_size: u64,

    /// The physical base 64-bit pointer to the contiguous bootstrap/initfs.
    bootstrap_base: u64,
    /// Size of contiguous bootstrap/initfs physical region, not necessarily page aligned.
    bootstrap_size: u64,
}

impl KernelArgs {
    pub(crate) fn print(&self) {
        crate::debug!(
            "Kernel: {:X}:{:X}",
            { self.kernel_base },
            self.kernel_base + self.kernel_size
        );
        crate::debug!(
            "Env: {:X}:{:X}",
            { self.env_base },
            self.env_base + self.env_size
        );
        crate::debug!(
            "HWDESC: {:X}:{:X}",
            { self.hwdesc_base },
            self.hwdesc_base + self.hwdesc_size
        );
        crate::debug!(
            "Areas: {:X}:{:X}",
            { self.areas_base },
            self.areas_base + self.areas_size
        );
        crate::debug!(
            "Bootstrap: {:X}:{:X}",
            { self.bootstrap_base },
            self.bootstrap_base + self.bootstrap_size
        );
    }

    pub(crate) fn bootstrap(&self) -> Bootstrap {
        Bootstrap {
            base: crate::memory::Frame::containing(crate::memory::PhysicalAddress::new(
                self.bootstrap_base as usize,
            )),
            page_count: (self.bootstrap_size as usize) / crate::memory::PAGE_SIZE,
            env: self.env(),
        }
    }

    pub(crate) fn env(&self) -> &'static [u8] {
        unsafe {
            slice::from_raw_parts(
                RmmA::phys_to_virt(PhysicalAddress::new(self.env_base as usize)).data()
                    as *const u8,
                self.env_size as usize,
            )
        }
    }

    pub(crate) fn acpi_rsdp(&self) -> Option<NonNull<u8>> {
        if self.hwdesc_base != 0 {
            let data = unsafe {
                slice::from_raw_parts(
                    RmmA::phys_to_virt(PhysicalAddress::new(self.hwdesc_base as usize)).data()
                        as *const u8,
                    self.hwdesc_size as usize,
                )
            };
            if data.starts_with(b"RSD PTR ") {
                Some(NonNull::from_ref(data).cast())
            } else {
                None
            }
        } else {
            None
        }
    }

    pub(crate) fn dtb(&self) -> Option<ferric_devicetree::Tree<'static>> {
        if self.hwdesc_base != 0 {
            let data = unsafe {
                slice::from_raw_parts(
                    RmmA::phys_to_virt(PhysicalAddress::new(self.hwdesc_base as usize)).data()
                        as *const u8,
                    self.hwdesc_size as usize,
                )
            };
            ferric_devicetree::Tree::new(data).ok()
        } else {
            None
        }
    }
}

pub(crate) fn init_env() -> &'static [u8] {
    BOOTSTRAP.get().expect("BOOTSTRAP was not set").env
}

extern "C" fn userspace_init() {
    let mut token = unsafe { CleanLockToken::new() };
    let bootstrap = BOOTSTRAP.get().expect("BOOTSTRAP was not set");
    unsafe { crate::syscall::process::usermode_bootstrap(bootstrap, &mut token) }
}

pub(crate) struct Bootstrap {
    pub(crate) base: crate::memory::Frame,
    pub(crate) page_count: usize,
    env: &'static [u8],
}

static BOOTSTRAP: spin::Once<Bootstrap> = spin::Once::new();
pub(crate) static AP_READY: AtomicBool = AtomicBool::new(false);
static BSP_READY: AtomicBool = AtomicBool::new(false);

/// This is the kernel entry point for the primary CPU. The arch crate is responsible for calling this
pub(crate) fn kmain(bootstrap: Bootstrap, kmain_kstack: Kstack) -> ! {
    let mut token = unsafe { CleanLockToken::new() };

    //Initialize the first context, stored in kernel/src/context/mod.rs
    context::init(&mut token, kmain_kstack);
    // EMPTY_CR3 and the BSP idle context must exist before secondary CPUs are
    // released into their own context initialization.
    BSP_READY.store(true, Ordering::Release);

    // Ferric Oxide (`kernel.time.one_shot`): the BSP's one-shot timer and its lateness
    // series, which needs the idle context above and runs before any other context exists.
    #[cfg(all(target_arch = "x86_64", feature = "time_one_shot"))]
    // SAFETY: once, on the BSP, with interrupts off, after its local APIC, its idle context
    // and the TSC calibration in `device::init_noncore`.
    unsafe {
        crate::arch::timer::init_cpu();
    }

    #[cfg(target_arch = "aarch64")]
    {
        crate::info!("SECONDARY CPU INIT");
        crate::arch::device::cpu::start_secondaries();
    }

    //Initialize global schemes, such as `acpi:`.
    scheme::init_globals();

    crate::debug!("BSP: {} CPUs", crate::cpu_count());

    // Ferric Oxide: a trace ring for each CPU, now that they are counted.
    #[cfg(feature = "trace")]
    crate::trace::init_rings();
    // Ferric Oxide: save the previous boot's crash dump and arm the region for this one.
    #[cfg(feature = "trace_crash")]
    crate::trace::crash::init();
    // Ferric Oxide: save the previous boot's log and keep this one's in the same memory.
    #[cfg(feature = "log_persist")]
    crate::log_persist::init();
    crate::debug!("Env: {:?}", ::core::str::from_utf8(bootstrap.env));

    BOOTSTRAP.call_once(|| bootstrap);

    profiling::ready_for_profiling();

    // The one-shot scheduler timer selftest (kernel.time.one_shot): validates
    // the BSP's one-shot timer and reports the measured firing accuracy. It
    // runs before the bootstrap context exists, so a PIT tick during its waits
    // has nothing to switch this CPU to.
    #[cfg(all(target_arch = "x86_64", feature = "time_one_shot"))]
    crate::arch::timer::selftest(&mut token);

    let owner = None; // kmain not owned by any fd
    match context::spawn(true, owner, userspace_init, &mut token) {
        Ok(context_lock) => {
            let mut context = context_lock.write(token.token());
            context.name.clear();
            context.name.push_str("[bootstrap]");

            // TODO: Remove these from kernel
            context.euid = 0;
            context.egid = 0;

            assert!(context.start(), "new bootstrap context is not yet started");
            let cpu_id = context.cpu_id;
            drop(context);

            wakeup_context(&context_lock, cpu_id, &mut token.downgrade());
        }
        Err(err) => {
            panic!("failed to spawn userspace_init: {:?}", err);
        }
    }

    #[cfg(all(target_arch = "x86_64", feature = "numa"))]
    numa::dump_info();

    run_userspace(&mut token)
}

/// This is the main kernel entry point for secondary CPUs
#[allow(unreachable_code, unused_variables, dead_code)]
pub(crate) fn kmain_ap(cpu_id: crate::cpu_set::LogicalCpuId, kmain_kstack: Kstack) -> ! {
    let mut token = unsafe { CleanLockToken::new() };

    AP_READY.store(true, Ordering::SeqCst);
    while !BSP_READY.load(Ordering::Acquire) {
        // Interrupts are still masked. The BSP can retire shared mappings while
        // these CPUs wait, so pending shootdowns must not depend on an IPI.
        crate::percpu::PercpuBlock::current().maybe_handle_tlb_shootdown();
        hint::spin_loop();
    }

    profiling::maybe_run_profiling_helper_forever(cpu_id);

    if !cfg!(feature = "multi_core") {
        crate::debug!("AP {}: Disabled", cpu_id);

        loop {
            unsafe {
                interrupt::disable();
                interrupt::halt();
            }
        }
    }

    context::init(&mut token, kmain_kstack);

    // Ferric Oxide (`kernel.time.one_shot`): this AP's one-shot timer and its lateness series.
    #[cfg(all(target_arch = "x86_64", feature = "time_one_shot"))]
    // SAFETY: once, on this AP, with interrupts off, after its local APIC and idle context;
    // the BSP calibrated the TSC before setting `BSP_READY`.
    unsafe {
        crate::arch::timer::init_cpu();
    }

    crate::debug!("AP {}", cpu_id);

    profiling::ready_for_profiling();

    run_userspace(&mut token);
}

fn run_userspace(token: &mut CleanLockToken) -> ! {
    // Ferric Oxide (`kernel.time.tickless_idle`): the scheduler owns the
    // timer once the boot lateness series and selftest have finished, so boot
    // PIT and IPI ticks before this point leave the selftest alone.
    #[cfg(all(target_arch = "x86_64", feature = "time_tickless_idle"))]
    crate::context::tickless_kernel::enable();
    loop {
        unsafe {
            interrupt::disable();
            match context::switch(context::ScheduleReason::Reconsider, token) {
                SwitchResult::Switched => {
                    interrupt::enable_and_nop();
                }
                SwitchResult::AllContextsIdle => {
                    // Ferric Oxide (issue #200): a wake-up still in the local list here has
                    // no interrupt behind it (a contended switch re-pushed it, or a direct
                    // switch came back), so halting would leave it until another interrupt,
                    // which on an otherwise idle (tickless) system may never come. Checked
                    // with interrupts disabled; a wake-up IPI after this point ends the halt
                    // and returns past it (see `ipi::wakeup`).
                    if !crate::percpu::PercpuBlock::current()
                        .switch_internals
                        .local_wakeup_list
                        .borrow()
                        .is_empty()
                    {
                        interrupt::enable_and_nop();
                        continue;
                    }
                    // Ferric Oxide (`kernel.time.tickless_idle`): program this CPU's
                    // one-shot timer from the sched-core deadline selection, or service
                    // an already-due deadline before halting.
                    #[cfg(all(target_arch = "x86_64", feature = "time_tickless_idle"))]
                    if crate::context::tickless_kernel::before_halt(token) {
                        interrupt::enable_and_nop();
                        continue;
                    }
                    // Enable interrupts, then halt CPU (to save power) until the next interrupt is actually fired.
                    interrupt::enable_and_halt();
                }
                // Ferric Oxide: a runnable context is waiting on a lock another CPU holds for
                // a moment; halting would leave it until the next timer interrupt.
                SwitchResult::Contended => {
                    interrupt::enable_and_nop();
                    core::hint::spin_loop();
                }
            }
        }
    }
}
