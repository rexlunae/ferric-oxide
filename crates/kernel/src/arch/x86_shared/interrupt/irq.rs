use core::sync::atomic::{AtomicUsize, Ordering};

use alloc::vec::Vec;

use crate::{
    arch::{
        device::{
            ioapic, local_apic, pic, pit,
            serial::{COM1, COM2},
        },
        ipi::{ipi, IpiKind, IpiTarget},
    },
    context::{self, timeout},
    percpu::PercpuBlock,
    scheme::{
        irq::{irq_trigger, vector_trigger},
        serio::serio_input,
    },
    sync::CleanLockToken,
    time,
};

#[repr(u8)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum IrqMethod {
    Pic = 0,
    Apic = 1,
}

static SPURIOUS_COUNT_IRQ7: AtomicUsize = AtomicUsize::new(0);
static SPURIOUS_COUNT_IRQ15: AtomicUsize = AtomicUsize::new(0);

pub fn spurious_count_irq7() -> usize {
    SPURIOUS_COUNT_IRQ7.load(Ordering::Relaxed)
}
pub fn spurious_count_irq15() -> usize {
    SPURIOUS_COUNT_IRQ15.load(Ordering::Relaxed)
}
pub fn spurious_count() -> usize {
    spurious_count_irq7() + spurious_count_irq15()
}
pub fn spurious_irq_resource(_token: &mut CleanLockToken) -> syscall::Result<Vec<u8>> {
    match irq_method() {
        IrqMethod::Apic => Ok(Vec::from(&b"(not implemented for APIC yet)"[..])),
        IrqMethod::Pic => Ok(alloc::format!(
            "{}\tIRQ7\n{}\tIRQ15\n{}\ttotal\n",
            spurious_count_irq7(),
            spurious_count_irq15(),
            spurious_count()
        )
        .into_bytes()),
    }
}

static IRQ_METHOD: AtomicUsize = AtomicUsize::new(IrqMethod::Pic as usize);

pub fn set_irq_method(method: IrqMethod) {
    IRQ_METHOD.store(method as usize, core::sync::atomic::Ordering::Release);
}

fn irq_method() -> IrqMethod {
    let raw = IRQ_METHOD.load(core::sync::atomic::Ordering::Acquire);

    match raw {
        0 => IrqMethod::Pic,
        1 => IrqMethod::Apic,
        _ => unreachable!(),
    }
}

/// Notify the IRQ scheme that an IRQ has been registered. This should mask the IRQ until the
/// scheme user unmasks it ("acknowledges" it).
unsafe fn trigger(irq: u8) {
    unsafe {
        match irq_method() {
            IrqMethod::Pic => {
                if irq < 16 {
                    pic_mask(irq)
                }
            }
            IrqMethod::Apic => ioapic_mask(irq),
        }
        let mut token = CleanLockToken::new();
        irq_trigger(irq, &mut token);
    }
}

/// Unmask the IRQ. This is called from the IRQ scheme, which does this when a user process has
/// processed the IRQ.
pub unsafe fn acknowledge(irq: usize) {
    unsafe {
        match irq_method() {
            IrqMethod::Pic => {
                if irq < 16 {
                    pic_unmask(irq)
                }
            }
            IrqMethod::Apic => ioapic_unmask(irq),
        }
    }
}

/// Sends an end-of-interrupt, so that the interrupt controller can go on to the next one.
pub unsafe fn eoi(irq: u8) {
    unsafe {
        PercpuBlock::current().stats.add_irq(irq);

        match irq_method() {
            IrqMethod::Pic => {
                if irq < 16 {
                    pic_eoi(irq)
                }
            }
            IrqMethod::Apic => lapic_eoi(),
        }
    }
}

unsafe fn pic_mask(irq: u8) {
    unsafe {
        debug_assert!(irq < 16);

        if irq >= 8 {
            pic::slave().mask_set(irq - 8);
        } else {
            pic::master().mask_set(irq);
        }
    }
}

unsafe fn ioapic_mask(irq: u8) {
    unsafe {
        ioapic::mask(irq);
    }
}

unsafe fn pic_eoi(irq: u8) {
    unsafe {
        debug_assert!(irq < 16);

        if irq >= 8 {
            pic::master().ack();
            pic::slave().ack();
        } else {
            pic::master().ack();
        }
    }
}

// Ferric Oxide: through the safe EOI.
fn lapic_eoi() {
    local_apic::eoi()
}

unsafe fn pic_unmask(irq: usize) {
    unsafe {
        debug_assert!(irq < 16);

        if irq >= 8 {
            pic::slave().mask_clear(irq as u8 - 8);
        } else {
            pic::master().mask_clear(irq as u8);
        }
    }
}

unsafe fn ioapic_unmask(irq: usize) {
    unsafe {
        ioapic::unmask(irq as u8);
    }
}

crate::interrupt_stack!(pit_stack, |_stack| {
    // Saves CPU time by not sending IRQ event irq_trigger(0);

    let mut token = unsafe { CleanLockToken::new() };
    {
        *time::OFFSET.write(token.token()) += pit::RATE;
    }

    // Ferric Oxide: the sched.tick tracepoint (`kernel.trace`): one record per
    // periodic PIT interrupt, counting the ticks the tickless work must stop.
    crate::trace::trace_event!(ferric_trace::kernel::SCHED_TICK);

    unsafe { eoi(0) };

    // Wake up other CPUs
    ipi(IpiKind::Pit, IpiTarget::Other);

    // Any better way of doing this?
    timeout::trigger(&mut token);

    // Switch after a sufficient amount of time since the last switch.
    context::switch::tick(&mut token);
});

crate::interrupt!(keyboard, || {
    let data: u8;
    unsafe { core::arch::asm!("in al, 0x60", out("al") data) };

    unsafe { eoi(1) };

    let mut token = unsafe { CleanLockToken::new() };
    serio_input(0, data, &mut token);
});

crate::interrupt!(cascade, || {
    // No need to do any operations on cascade
    unsafe { eoi(2) };
});

crate::interrupt!(com2, || {
    let mut token = unsafe { CleanLockToken::new() };
    COM2.lock().receive(&mut token);
    unsafe { eoi(3) };
});

crate::interrupt!(com1, || {
    let mut token = unsafe { CleanLockToken::new() };
    COM1.lock().receive(&mut token);
    unsafe { eoi(4) };
});

crate::interrupt!(lpt2, || {
    unsafe {
        trigger(5);
        eoi(5);
    }
});

crate::interrupt!(floppy, || {
    unsafe {
        trigger(6);
        eoi(6);
    }
});

crate::interrupt!(lpt1, || {
    unsafe {
        if irq_method() == IrqMethod::Pic && pic::master().isr() & (1 << 7) == 0 {
            // the IRQ was spurious, ignore it but increment a counter.
            SPURIOUS_COUNT_IRQ7.fetch_add(1, Ordering::Relaxed);
            return;
        }
        trigger(7);
        eoi(7);
    }
});

crate::interrupt!(rtc, || {
    unsafe {
        trigger(8);
        eoi(8);
    }
});

crate::interrupt!(pci1, || {
    unsafe {
        trigger(9);
        eoi(9);
    }
});

crate::interrupt!(pci2, || {
    unsafe {
        trigger(10);
        eoi(10);
    }
});

crate::interrupt!(pci3, || {
    unsafe {
        trigger(11);
        eoi(11);
    }
});

crate::interrupt!(mouse, || {
    let data: u8;
    unsafe { core::arch::asm!("in al, 0x60", out("al") data) };

    unsafe { eoi(12) };

    let mut token = unsafe { CleanLockToken::new() };
    serio_input(1, data, &mut token);
});

crate::interrupt!(fpu, || {
    unsafe {
        trigger(13);
        eoi(13);
    }
});

crate::interrupt!(ata1, || {
    unsafe {
        trigger(14);
        eoi(14);
    }
});

crate::interrupt!(ata2, || {
    unsafe {
        if irq_method() == IrqMethod::Pic && pic::slave().isr() & (1 << 7) == 0 {
            SPURIOUS_COUNT_IRQ15.fetch_add(1, Ordering::Relaxed);
            pic::master().ack();
            return;
        }
        trigger(15);
        eoi(15);
    }
});

crate::interrupt_stack!(lapic_timer, |_stack| {
    // The one-shot scheduler timer (kernel.time.one_shot): the handler marks
    // the armed deadline fired; the periodic path kept the log before. It uses
    // the full `interrupt_stack!` frame so the tickless preemption path can
    // run the signal pass on the context's own complete `InterruptStack`.
    #[cfg(feature = "time_one_shot")]
    {
        crate::arch::timer::handle_fire();
        lapic_eoi();
        // Ferric Oxide (`kernel.time.tickless_idle`): a tickless-armed deadline
        // that fired delivers timers, reconsiders scheduling and re-arms.
        #[cfg(all(target_arch = "x86_64", feature = "time_tickless_idle"))]
        crate::context::tickless_kernel::on_timer_fire();
    }
    #[cfg(not(feature = "time_one_shot"))]
    {
        crate::println!("Local apic timer interrupt");
        lapic_eoi();
    }
});
#[cfg(feature = "profiling")]
crate::interrupt!(aux_timer, || {
    lapic_eoi();
    crate::ipi::ipi(IpiKind::Profile, IpiTarget::Other);
});

crate::interrupt!(lapic_error, || {
    crate::error!("Local apic internal error: ESR={:#0x}", unsafe {
        local_apic::the_local_apic().esr()
    });
    lapic_eoi();
});

crate::interrupt_error!(generic_irq, |_stack, code| {
    let mut token = unsafe { CleanLockToken::new() };

    // The reason why 128 is subtracted and added from the code, is that PUSH imm8 sign-extends the
    // value, and the longer PUSH imm32 would make the generic_interrupts table twice as large
    // (containing lots of useless NOPs).
    // Ferric Oxide: a vector reserved on this CPU, so it is this CPU's interrupt.
    vector_trigger((code as i32).wrapping_add(128) as u8, &mut token);

    lapic_eoi();
});

// Ferric Oxide (IBT, see arch/x86_64/ibt.rs): each stub is an IDT target, so with indirect
// branch tracking it starts with `endbr64` and the stubs are 16 bytes apart instead of 8.
#[cfg(target_arch = "x86_64")]
const STUB_ENDBR: bool = crate::arch::ibt::COMPILED;
#[cfg(not(target_arch = "x86_64"))]
const STUB_ENDBR: bool = false;

/// Ferric Oxide: distance between the generic interrupt stubs (`push imm8; jmp rel32`, plus
/// `endbr64` with IBT).
pub const GENERIC_INTERRUPT_STUB_SIZE: usize = if STUB_ENDBR { 16 } else { 8 };

core::arch::global_asm!("
    .globl __generic_interrupts_start
    .globl __generic_interrupts_end
    .balign {stub_size}
__generic_interrupts_start:
    n = 0
    .rept 224
    .if {endbr}
    endbr64
    .endif
    push (n - 128)
    jmp {}
    .balign {stub_size}
    n = n + 1
    .endr
__generic_interrupts_end:
", sym generic_irq, stub_size = const GENERIC_INTERRUPT_STUB_SIZE, endbr = const STUB_ENDBR as u8);

unsafe extern "C" {
    pub fn __generic_interrupts_start();
    pub fn __generic_interrupts_end();
}
