//! Cross-CPU wake-up routing and schedule drain rules.
//!
//! The kernel owns the per-CPU wake-up lists, their lock tokens, IPI delivery
//! and the run queues. This module holds the pure decisions around them so
//! host tests can exercise the same rules with fake CPUs:
//!
//! - [`wakeup_route`] decides whether a targeted wake-up stays on the waking
//!   CPU or goes on the target CPU's cross-CPU list with one wake-up IPI.
//! - [`forward_wakeups`] enqueues every forwarded context before sending one
//!   IPI to each distinct target CPU that accepted one.
//! - [`drain_remote`] moves a CPU's cross-CPU list into its local list. Running
//!   it at the start of `schedule` is the fallback for a wake-up whose IPI was
//!   suppressed or not yet handled, including on an idle or blocked CPU.
//!
//! # Examples
//!
//! ```
//! use ferric_sched_core::wakeup::{WakeupRoute, wakeup_route};
//!
//! // CPU 1 is online, so a wake-up targeted at it routes remotely.
//! let route = wakeup_route(0_u32, Some(1), |cpu| cpu < 4);
//! assert_eq!(route, WakeupRoute::Remote { cpu: 1 });
//!
//! // A missing or offline target stays on the waking CPU.
//! assert_eq!(wakeup_route(0_u32, None, |_| true), WakeupRoute::Local);
//! assert_eq!(
//!     wakeup_route(0_u32, Some(7), |cpu| cpu < 4),
//!     WakeupRoute::Local
//! );
//! ```

/// A dense logical CPU identity usable in a wake-up target set.
pub trait CpuId: Copy + Eq {
    /// Returns this CPU's dense logical index.
    fn index(self) -> usize;

    /// Reconstructs the identity for dense logical index `index`.
    fn from_index(index: usize) -> Self;
}

/// Where a wake-up belongs after its target CPU is resolved.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WakeupRoute<C> {
    /// Queue on the waking CPU's local wake-up list.
    Local,
    /// Queue on the target CPU's cross-CPU wake-up list and send it one wake-up IPI.
    Remote {
        /// Target CPU that owns the cross-CPU wake-up list.
        cpu: C,
    },
}

/// Chooses local or remote delivery for a wake-up requested for `target`.
///
/// `current` is the waking CPU. A wake-up stays local when `target` is absent,
/// names the current CPU, or names a CPU without a live per-CPU block
/// (`is_online` returns false). Otherwise the wake-up belongs on the target
/// CPU's cross-CPU list and that CPU receives one wake-up IPI.
///
/// `is_online` is not called when the target is absent or is `current`.
pub fn wakeup_route<C: Copy + Eq>(
    current: C,
    target: Option<C>,
    is_online: impl FnOnce(C) -> bool,
) -> WakeupRoute<C> {
    match target {
        Some(cpu) if cpu != current && is_online(cpu) => WakeupRoute::Remote { cpu },
        _ => WakeupRoute::Local,
    }
}

/// Moves every cross-CPU wake-up into the local wake-up list, preserving order.
///
/// `remote` is consumed and appended to `local`, so the target queue's own
/// `Extend` implementation (and its capacity reservation) is used. Returns the
/// number of items moved. `schedule` runs this before its wake-up pass, so a
/// wake-up whose IPI was suppressed or has not arrived yet still runs on the
/// target CPU's next schedule, whether that CPU is idle or blocked.
pub fn drain_remote<T>(
    remote: impl IntoIterator<Item = T>,
    local: &mut impl core::iter::Extend<T>,
) -> usize {
    let mut drained = 0;
    local.extend(remote.into_iter().inspect(|_| drained += 1));
    drained
}

/// Queues forwarded wake-ups, then sends one IPI to each distinct target CPU.
///
/// `forward` yields `(target_cpu, context)` pairs. `enqueue` receives every
/// pair in order and returns whether the context was queued for that CPU (for
/// example, whether its per-CPU block is live). After all accepted contexts
/// are queued, `send_ipi` runs once per distinct accepting target CPU in
/// increasing CPU order. A target that accepted no context receives no IPI.
///
/// `TARGET_WORDS` is the number of `u64` words in the target set and bounds
/// the representable CPU indices to `TARGET_WORDS * 64`. The caller picks the
/// capacity matching its logical CPU count; no allocation occurs.
///
/// Returns the number of distinct CPUs that received an IPI.
pub fn forward_wakeups<T, C, const TARGET_WORDS: usize>(
    forward: impl IntoIterator<Item = (C, T)>,
    mut enqueue: impl FnMut(C, T) -> bool,
    mut send_ipi: impl FnMut(C),
) -> usize
where
    C: CpuId,
{
    let mut targets = WakeupTargets::<TARGET_WORDS>::new();
    for (target, context) in forward {
        if enqueue(target, context) {
            targets.insert(target);
        }
    }
    let mut sent = 0;
    targets.for_each(|target| {
        send_ipi(target);
        sent += 1;
    });
    sent
}

/// Distinct accepted forwarding targets, held in a fixed bitset.
struct WakeupTargets<const WORDS: usize> {
    words: [u64; WORDS],
}

impl<const WORDS: usize> WakeupTargets<WORDS> {
    const fn new() -> Self {
        Self { words: [0; WORDS] }
    }

    fn insert<C: CpuId>(&mut self, cpu: C) -> bool {
        let index = cpu.index();
        let Some(word) = self.words.get_mut(index / 64) else {
            return false;
        };
        let mask = 1_u64 << (index % 64);
        let fresh = *word & mask == 0;
        *word |= mask;
        fresh
    }

    fn for_each<C: CpuId>(&self, mut visit: impl FnMut(C)) {
        for (word_index, word) in self.words.iter().enumerate() {
            let mut bits = *word;
            while bits != 0 {
                let bit = bits.trailing_zeros() as usize;
                bits &= bits - 1;
                visit(C::from_index(word_index * 64 + bit));
            }
        }
    }
}
