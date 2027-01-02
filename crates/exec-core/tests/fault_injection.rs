//! Deterministic host fault-injection, isolation, teardown, race and capacity
//! tests for `ferric-exec-core` (Refs #184).
//!
//! Every test here is deterministic and uses zero wall-clock sleeps: time only
//! advances via [`FakeClock`], and threaded tests synchronize explicitly with
//! barriers and channels.

#![cfg(feature = "alloc")]

extern crate alloc;

use alloc::rc::Rc;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::cell::{Cell, RefCell};
use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::collections::BTreeMap;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::{Barrier, mpsc};

use ferric_exec_core::{
    AdmissionError, CancelError, Clock, Config, ConfigError, Executor, FakeClock, JoinOutcome,
    Notify, Step, TaskId, TaskState, Waker,
};

/// Records how many times it was dropped.
struct DropCounter(Rc<Cell<usize>>);

impl Drop for DropCounter {
    fn drop(&mut self) {
        self.0.set(self.0.get() + 1);
    }
}

/// Thread-safe drop counter for `Send` task captures or cross-thread checks.
struct AtomicDropCounter(Arc<AtomicUsize>);

impl Drop for AtomicDropCounter {
    fn drop(&mut self) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
}

/// Panics when dropped, modelling a faulty task destructor during completion,
/// cancellation or teardown.
struct PanicOnDrop {
    drops: Rc<Cell<usize>>,
    armed: bool,
}

impl Drop for PanicOnDrop {
    fn drop(&mut self) {
        self.drops.set(self.drops.get() + 1);
        if self.armed && !std::thread::panicking() {
            panic!("injected destructor fault");
        }
    }
}

/// Calls wake and cancel on another task's waker when dropped, and records
/// whether that waker was already stale when the destructor ran.
struct WakeOtherOnDrop {
    other: Waker,
    saw_stale: Rc<Cell<Option<bool>>>,
    drops: Rc<Cell<usize>>,
}

impl Drop for WakeOtherOnDrop {
    fn drop(&mut self) {
        self.drops.set(self.drops.get() + 1);
        self.saw_stale.set(Some(self.other.is_stale()));
        self.other.wake_by_ref();
        self.other.cancel();
    }
}

/// Counting `Notify` implementation for verifying latched sleep handshakes.
#[derive(Default)]
struct CountingNotify {
    count: AtomicUsize,
}

impl CountingNotify {
    fn count(&self) -> usize {
        self.count.load(Ordering::SeqCst)
    }
}

impl Notify for CountingNotify {
    fn notify(&self) {
        self.count.fetch_add(1, Ordering::SeqCst);
    }
}

/// Simple deterministic xorshift64 PRNG so seeded stress tests need no external
/// dependency and replay identically on every host.
struct SeededRng(u64);

impl SeededRng {
    fn new(seed: u64) -> Self {
        assert_ne!(seed, 0, "xorshift64 seed must be non-zero");
        Self(seed)
    }

    fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }

    fn gen_range(&mut self, upper: usize) -> usize {
        (self.next_u64() as usize) % upper
    }
}

fn new_executor(capacity: u16, budget: u16) -> (Arc<FakeClock>, Executor) {
    let clock = Arc::new(FakeClock::new());
    let exec = Executor::new(
        Arc::clone(&clock) as Arc<dyn Clock>,
        Config::new(capacity, budget).expect("valid test config"),
    );
    (clock, exec)
}

fn new_notifying_executor(
    capacity: u16,
    budget: u16,
) -> (Arc<FakeClock>, Arc<CountingNotify>, Executor) {
    let clock = Arc::new(FakeClock::new());
    let notify = Arc::new(CountingNotify::default());
    let exec = Executor::with_notifier(
        Arc::clone(&clock) as Arc<dyn Clock>,
        Config::new(capacity, budget).expect("valid test config"),
        Arc::clone(&notify) as Arc<dyn Notify>,
    );
    (clock, notify, exec)
}

// ---------------------------------------------------------------------------
// 1. Fault isolation
// ---------------------------------------------------------------------------

#[test]
fn panicking_task_body_is_isolated_and_does_not_corrupt_or_stall_siblings() {
    let (_clock, notify, mut exec) = new_notifying_executor(4, 4);
    let panic_drops = Rc::new(Cell::new(0));
    let sibling_runs = Rc::new(Cell::new(0));

    let a = exec.spawn(|_| Step::Done { result: 1 }).expect("spawn a");
    let b = exec
        .spawn({
            let guard = DropCounter(Rc::clone(&panic_drops));
            move |_| {
                let _keep = &guard;
                panic!("injected task body fault");
            }
        })
        .expect("spawn b");
    let c = exec
        .spawn({
            let runs = Rc::clone(&sibling_runs);
            move |_| {
                runs.set(runs.get() + 1);
                Step::Done { result: 3 }
            }
        })
        .expect("spawn c");
    let d = exec
        .spawn({
            let mut armed = false;
            move |_| {
                if !armed {
                    armed = true;
                    Step::Wait
                } else {
                    Step::Done { result: 4 }
                }
            }
        })
        .expect("spawn d");

    let b_waker = exec.waker(b).expect("b waker");
    let d_waker = exec.waker(d).expect("d waker");

    let res = catch_unwind(AssertUnwindSafe(|| exec.poll()));
    assert!(res.is_err(), "panicking task must unwind to caller");

    // Task A finished before B panicked; B's body dropped exactly once and its
    // slot settled cleanly as Cancelled instead of wedging in Running.
    assert_eq!(exec.state(a), Some(TaskState::Completed));
    assert_eq!(panic_drops.get(), 1, "panicking body drops exactly once");
    assert_eq!(exec.state(b), Some(TaskState::Cancelled));
    assert!(b_waker.is_stale(), "panicked task waker becomes stale");
    assert_eq!(exec.cancel(b), Err(CancelError::NotLive));

    // Sibling tasks C and D still make full progress on the next poll.
    let outcome = exec.poll();
    assert_eq!(outcome.ran, 2, "C completes and D enters Waiting");
    assert_eq!(sibling_runs.get(), 1);
    assert_eq!(exec.state(c), Some(TaskState::Completed));
    assert_eq!(exec.state(d), Some(TaskState::Waiting));

    // Arm sleep: waking the panicked task's stale waker must be inert; waking D
    // signals the worker and completes D.
    assert!(exec.prepare_sleep());
    b_waker.wake_by_ref();
    b_waker.cancel();
    assert_eq!(notify.count(), 0, "stale wake after panic must not notify");
    d_waker.wake();
    assert_eq!(notify.count(), 1, "live sibling wake signals armed worker");
    let outcome = exec.poll();
    assert_eq!(outcome.ran, 1);
    assert_eq!(outcome.woken, 1);

    // Joining reaps all four slots cleanly, including the panicked one.
    assert_eq!(exec.join(a), Some(JoinOutcome::Done(1)));
    assert_eq!(exec.join(b), Some(JoinOutcome::Cancelled));
    assert_eq!(exec.join(b), None);
    assert_eq!(exec.join(c), Some(JoinOutcome::Done(3)));
    assert_eq!(exec.join(d), Some(JoinOutcome::Done(4)));

    // All 4 slots are free again and can be reused with incremented generations.
    let mut respawned = Vec::new();
    for i in 0..4u64 {
        respawned.push(
            exec.spawn(move |_| Step::Done { result: i })
                .expect("reuse"),
        );
    }
    assert_eq!(exec.poll().ran, 4);
    for (i, id) in respawned.into_iter().enumerate() {
        assert_eq!(exec.join(id), Some(JoinOutcome::Done(i as u64)));
    }
    assert_eq!(exec.stats().spawned, 8);
    assert_eq!(exec.stats().completed, 7);
    assert_eq!(exec.stats().cancelled, 1);
    assert_eq!(exec.stats().reaped, 8);
}

#[test]
fn panicking_detached_task_auto_reaps_and_restores_pool_capacity() {
    let (_clock, mut exec) = new_executor(1, 2);
    let drops = Rc::new(Cell::new(0));
    let id = exec
        .spawn({
            let guard = DropCounter(Rc::clone(&drops));
            move |_| {
                let _keep = &guard;
                panic!("detached task fault");
            }
        })
        .expect("spawn");
    let waker = exec.waker(id).expect("waker");
    exec.drop_interest(id);

    let res = catch_unwind(AssertUnwindSafe(|| exec.poll()));
    assert!(res.is_err());
    assert_eq!(drops.get(), 1);
    assert!(waker.is_stale());
    assert_eq!(exec.state(id), None, "detached panic reaps immediately");
    assert_eq!(exec.stats().cancelled, 1);
    assert_eq!(exec.stats().reaped, 1);

    // The single slot is immediately usable again with a higher generation.
    let next = exec
        .spawn(|_| Step::Done { result: 99 })
        .expect("reclaimed slot");
    assert_eq!(next.index(), id.index());
    assert_ne!(next.generation(), id.generation());
    assert_eq!(exec.poll().ran, 1);
    assert_eq!(exec.join(next), Some(JoinOutcome::Done(99)));
}

#[test]
fn panicking_task_destructor_on_completion_and_cancel_preserves_executor_state() {
    // Subcase A: body returns Step::Done, but dropping the captured state panics.
    let (_clock, mut exec) = new_executor(2, 4);
    let done_drops = Rc::new(Cell::new(0));
    let faulty = exec
        .spawn({
            let guard = PanicOnDrop {
                drops: Rc::clone(&done_drops),
                armed: true,
            };
            move |_| {
                let _keep = &guard;
                Step::Done { result: 77 }
            }
        })
        .expect("spawn faulty");
    let healthy = exec
        .spawn(|_| Step::Done { result: 88 })
        .expect("spawn healthy");
    let faulty_waker = exec.waker(faulty).expect("waker");

    let res = catch_unwind(AssertUnwindSafe(|| exec.poll()));
    assert!(res.is_err(), "destructor panic propagates");
    assert_eq!(done_drops.get(), 1);
    assert!(faulty_waker.is_stale());
    assert_eq!(
        exec.state(faulty),
        Some(TaskState::Completed),
        "completion settles before body drops"
    );
    assert_eq!(exec.join(faulty), Some(JoinOutcome::Done(77)));

    // Healthy sibling still runs to completion and capacity recovers.
    assert_eq!(exec.poll().ran, 1);
    assert_eq!(exec.join(healthy), Some(JoinOutcome::Done(88)));
    assert_eq!(exec.stats().completed, 2);
    assert_eq!(exec.stats().reaped, 2);

    // Subcase B: detached waiting task panics in Drop when cancelled.
    let (_clock, mut exec) = new_executor(1, 2);
    let cancel_drops = Rc::new(Cell::new(0));
    let id = exec
        .spawn({
            let guard = PanicOnDrop {
                drops: Rc::clone(&cancel_drops),
                armed: true,
            };
            move |_| {
                let _keep = &guard;
                Step::Wait
            }
        })
        .expect("spawn");
    let waker = exec.waker(id).expect("waker");
    assert_eq!(exec.poll().ran, 1);
    exec.drop_interest(id);

    let res = catch_unwind(AssertUnwindSafe(|| exec.cancel(id)));
    assert!(res.is_err());
    assert_eq!(cancel_drops.get(), 1);
    assert!(waker.is_stale());
    assert_eq!(exec.state(id), None, "detached cancel reaped before drop");
    assert_eq!(exec.stats().cancelled, 1);
    assert_eq!(exec.stats().reaped, 1);
    let replacement = exec
        .spawn(|_| Step::Done { result: 5 })
        .expect("slot freed");
    assert_eq!(exec.poll().ran, 1);
    assert_eq!(exec.join(replacement), Some(JoinOutcome::Done(5)));
}

#[test]
fn panicking_remote_cancel_drop_during_drain_does_not_strand_sibling_wake() {
    let (_clock, notify, mut exec) = new_notifying_executor(4, 4);
    let cancel_drops = Rc::new(Cell::new(0));
    let sibling_runs = Rc::new(Cell::new(0));

    let earlier = exec
        .spawn({
            let guard = PanicOnDrop {
                drops: Rc::clone(&cancel_drops),
                armed: true,
            };
            move |_| {
                let _keep = &guard;
                Step::Wait
            }
        })
        .expect("spawn earlier");
    let sibling = exec
        .spawn({
            let runs = Rc::clone(&sibling_runs);
            move |_| {
                let step = runs.get() + 1;
                runs.set(step);
                match step {
                    1 | 2 => Step::Wait,
                    _ => Step::Done { result: 99 },
                }
            }
        })
        .expect("spawn sibling");

    assert_eq!(
        earlier.index() / 64,
        sibling.index() / 64,
        "both tasks must share one 64-slot hint word"
    );
    assert!(
        earlier.index() < sibling.index(),
        "earlier task must be drained before sibling in the same word"
    );

    let earlier_waker = exec.waker(earlier).expect("earlier waker");
    let sibling_waker = exec.waker(sibling).expect("sibling waker");

    // Move both tasks into Waiting.
    assert_eq!(exec.poll().ran, 2);
    assert_eq!(exec.state(earlier), Some(TaskState::Waiting));
    assert_eq!(exec.state(sibling), Some(TaskState::Waiting));
    assert!(!exec.schedulable());

    // Queue a remote cancel (whose destructor panics) on the earlier bit and a
    // remote wake on the later sibling bit in the same 64-slot word.
    earlier_waker.cancel();
    sibling_waker.wake();

    let res = catch_unwind(AssertUnwindSafe(|| exec.poll()));
    assert!(
        res.is_err(),
        "panicking destructor during drain must unwind to caller"
    );
    assert_eq!(cancel_drops.get(), 1);
    assert_eq!(exec.state(earlier), Some(TaskState::Cancelled));
    assert!(earlier_waker.is_stale());

    // The sibling's wake must remain observable after the unwind: prepare_sleep
    // must not report sleepable, a repeated wake must not be silently swallowed,
    // and the next poll/drain must wake and run the sibling.
    assert_eq!(exec.state(sibling), Some(TaskState::Waiting));
    assert!(
        exec.schedulable(),
        "unconsumed sibling wake must keep executor schedulable"
    );
    assert!(
        !exec.prepare_sleep(),
        "prepare_sleep must not sleep past a pending sibling wake"
    );
    sibling_waker.wake();
    assert!(
        !exec.prepare_sleep(),
        "repeated wake must leave pending sibling wake observable"
    );
    assert_eq!(notify.count(), 0);

    let outcome = exec.poll();
    assert_eq!(outcome.woken, 1, "subsequent drain must wake sibling");
    assert_eq!(outcome.ran, 1, "sibling must run after recovered wake");
    assert_eq!(sibling_runs.get(), 2);
    assert_eq!(exec.state(sibling), Some(TaskState::Waiting));

    // Hint accounting must also be exact: with sibling back in Waiting and no
    // pending notifications, prepare_sleep succeeds and a fresh wake completes it.
    assert!(!exec.schedulable());
    assert!(exec.prepare_sleep());
    sibling_waker.wake();
    assert_eq!(notify.count(), 1);
    let outcome = exec.poll();
    assert_eq!(outcome.woken, 1);
    assert_eq!(outcome.ran, 1);
    assert_eq!(sibling_runs.get(), 3);

    assert_eq!(exec.join(earlier), Some(JoinOutcome::Cancelled));
    assert_eq!(exec.join(sibling), Some(JoinOutcome::Done(99)));
    assert!(!exec.schedulable());
}

#[test]
fn isolated_worker_executors_survive_peer_worker_panic() {
    let clock = Arc::new(FakeClock::new());
    let notify_a = Arc::new(CountingNotify::default());
    let notify_b = Arc::new(CountingNotify::default());

    let mut exec_a = Executor::with_notifier(
        Arc::clone(&clock) as Arc<dyn Clock>,
        Config::new(2, 2).expect("config"),
        Arc::clone(&notify_a) as Arc<dyn Notify>,
    );
    let mut exec_b = Executor::with_notifier(
        Arc::clone(&clock) as Arc<dyn Clock>,
        Config::new(2, 2).expect("config"),
        Arc::clone(&notify_b) as Arc<dyn Notify>,
    );

    let b_task = exec_b
        .spawn({
            let mut step = 0u64;
            move |_| {
                step += 1;
                match step {
                    1 => Step::Wait,
                    2 => Step::WaitDeadline { deadline: 500 },
                    _ => Step::Done { result: 42 },
                }
            }
        })
        .expect("spawn b");
    let b_waker = exec_b.waker(b_task).expect("b waker");
    assert_eq!(exec_b.poll().ran, 1);
    assert!(exec_b.prepare_sleep());

    // Worker A's task wakes Worker B before panicking.
    let a_task = exec_a
        .spawn(move |_| {
            b_waker.wake();
            panic!("worker A task crash");
        })
        .expect("spawn a");
    let a_waker = exec_a.waker(a_task).expect("a waker");

    assert!(catch_unwind(AssertUnwindSafe(|| exec_a.poll())).is_err());
    assert!(a_waker.is_stale());
    drop(exec_a);

    // Worker B was notified, is unaffected by Worker A's panic and teardown,
    // and completes its full wake + deadline lifecycle.
    assert_eq!(notify_b.count(), 1);
    assert_eq!(exec_b.poll().ran, 1);
    assert_eq!(exec_b.state(b_task), Some(TaskState::Sleeping));
    assert_eq!(exec_b.next_deadline(), Some(500));

    // Stale waker from torn-down worker A does nothing.
    a_waker.wake();
    assert_eq!(notify_a.count(), 0);

    clock.advance(500);
    assert_eq!(exec_b.poll().ran, 1);
    assert_eq!(exec_b.join(b_task), Some(JoinOutcome::Done(42)));
}

// ---------------------------------------------------------------------------
// 2. Teardown
// ---------------------------------------------------------------------------

#[test]
fn executor_drop_with_all_task_states_releases_resources_once_without_leaks() {
    let (_clock, notify, mut exec) = new_notifying_executor(8, 8);
    let drops = Rc::new(Cell::new(0));
    let mut held_wakers = Vec::new();

    // 1. Waiting task
    let waiting = exec
        .spawn({
            let g = DropCounter(Rc::clone(&drops));
            move |_| {
                let _keep = &g;
                Step::Wait
            }
        })
        .expect("spawn waiting");
    held_wakers.push(exec.waker(waiting).expect("waker"));

    // 2. Sleeping task
    let sleeping = exec
        .spawn({
            let g = DropCounter(Rc::clone(&drops));
            move |_| {
                let _keep = &g;
                Step::WaitDeadline { deadline: 10_000 }
            }
        })
        .expect("spawn sleeping");
    held_wakers.push(exec.waker(sleeping).expect("waker"));

    // 3. Detached waiting task
    let detached = exec
        .spawn({
            let g = DropCounter(Rc::clone(&drops));
            move |_| {
                let _keep = &g;
                Step::Wait
            }
        })
        .expect("spawn detached");
    held_wakers.push(exec.waker(detached).expect("waker"));
    exec.drop_interest(detached);

    // 4. Completed unjoined task
    let completed = exec
        .spawn({
            let g = DropCounter(Rc::clone(&drops));
            move |_| {
                let _keep = &g;
                Step::Done { result: 7 }
            }
        })
        .expect("spawn completed");
    held_wakers.push(exec.waker(completed).expect("waker"));

    // 5. Cancelled unjoined task
    let cancelled = exec
        .spawn({
            let g = DropCounter(Rc::clone(&drops));
            move |_| {
                let _keep = &g;
                Step::Wait
            }
        })
        .expect("spawn cancelled");
    held_wakers.push(exec.waker(cancelled).expect("waker"));
    exec.cancel(cancelled).expect("cancel");

    // Advance waiting/sleeping/detached/completed into their states.
    assert_eq!(exec.poll().ran, 4);
    assert_eq!(
        drops.get(),
        2,
        "completed and cancelled bodies already dropped"
    );

    // 6. Ready (never polled) task added right before teardown.
    let ready = exec
        .spawn({
            let g = DropCounter(Rc::clone(&drops));
            move |_| {
                let _keep = &g;
                Step::Wait
            }
        })
        .expect("spawn ready");
    held_wakers.push(exec.waker(ready).expect("waker"));

    // Queue a remote wake for waiting before dropping the executor.
    held_wakers[0].wake_by_ref();

    drop(exec);
    assert_eq!(
        drops.get(),
        6,
        "all 6 spawned bodies dropped exactly once (no leak, no double-free)"
    );
    for waker in &held_wakers {
        assert!(waker.is_stale());
        waker.wake_by_ref();
        waker.cancel();
    }
    assert_eq!(notify.count(), 0);
    assert_eq!(drops.get(), 6);
}

#[test]
fn executor_drop_invalidates_all_wakers_before_running_task_destructors() {
    let (_clock, notify, mut exec) = new_notifying_executor(2, 4);
    let saw_stale = Rc::new(Cell::new(None));
    let drops_0 = Rc::new(Cell::new(0));
    let drops_1 = Rc::new(Cell::new(0));

    // Reserve slot 0 first so it is visited before slot 1 during Executor::drop.
    let slot0_waker_target: Rc<RefCell<Option<Waker>>> = Rc::new(RefCell::new(None));
    let t0 = exec
        .spawn({
            let target = Rc::clone(&slot0_waker_target);
            let saw_stale = Rc::clone(&saw_stale);
            let drops_0 = Rc::clone(&drops_0);
            let mut guard: Option<WakeOtherOnDrop> = None;
            move |_| {
                if guard.is_none() {
                    let other = target.borrow_mut().take().expect("target waker installed");
                    guard = Some(WakeOtherOnDrop {
                        other,
                        saw_stale: Rc::clone(&saw_stale),
                        drops: Rc::clone(&drops_0),
                    });
                }
                Step::Wait
            }
        })
        .expect("spawn t0");
    let t1 = exec
        .spawn({
            let g = DropCounter(Rc::clone(&drops_1));
            move |_| {
                let _keep = &g;
                Step::Wait
            }
        })
        .expect("spawn t1");
    assert_eq!(t0.index(), 0);
    assert_eq!(t1.index(), 1);

    let waker_t1 = exec.waker(t1).expect("t1 waker");
    *slot0_waker_target.borrow_mut() = Some(waker_t1.clone());

    assert_eq!(exec.poll().ran, 2);
    assert!(
        exec.prepare_sleep(),
        "worker arms sleep latch before teardown"
    );

    drop(exec);

    assert_eq!(drops_0.get(), 1);
    assert_eq!(drops_1.get(), 1);
    assert_eq!(
        saw_stale.get(),
        Some(true),
        "slot 1's waker must already be stale before slot 0's destructor runs"
    );
    assert_eq!(
        notify.count(),
        0,
        "teardown must disarm the sleep latch before running destructors"
    );
    assert!(waker_t1.is_stale());
}

#[test]
fn repeated_create_cancel_teardown_cycles_return_resources_to_baseline() {
    let (clock, mut exec) = new_executor(16, 8);
    let total_drops = Rc::new(Cell::new(0));
    let mut rng = SeededRng::new(0x1840_C4CE_1E55_0001);
    let mut total_spawned = 0usize;

    for cycle in 0..250u64 {
        let mut live_ids = Vec::new();
        let mut detached_ids = Vec::new();
        let mut wakers = Vec::new();

        // Fill the entire pool every cycle.
        for slot in 0..16u64 {
            let mode = rng.gen_range(5);
            let deadline = clock.now().saturating_add(100 + slot * 10);
            let guard = DropCounter(Rc::clone(&total_drops));
            let mut ran_once = false;
            let id = exec
                .spawn(move |ctx| {
                    let _keep = &guard;
                    if ctx.cancel_requested() {
                        return Step::Cancelled;
                    }
                    match mode {
                        0 => Step::Done { result: cycle },
                        1 => Step::Wait,
                        2 => Step::WaitDeadline { deadline },
                        3 => {
                            if !ran_once {
                                ran_once = true;
                                Step::Yield
                            } else {
                                Step::Done { result: cycle }
                            }
                        }
                        _ => {
                            if !ran_once {
                                ran_once = true;
                                ctx.wake();
                                Step::Wait
                            } else {
                                Step::Wait
                            }
                        }
                    }
                })
                .expect("pool has exact baseline capacity at cycle start");
            total_spawned += 1;
            let waker = exec.waker(id).expect("waker");
            wakers.push(waker);
            if rng.gen_range(3) == 0 {
                exec.drop_interest(id);
                detached_ids.push(id);
            } else {
                live_ids.push(id);
            }
        }
        assert_eq!(exec.spawn(|_| Step::Wait), Err(AdmissionError::PoolFull));

        // Poll partially, advance time, fire some remote wakes/cancels.
        exec.poll();
        clock.advance(150);
        for waker in &wakers {
            match rng.gen_range(3) {
                0 => waker.wake_by_ref(),
                1 => waker.cancel(),
                _ => {}
            }
        }
        exec.poll();

        // Cancel every remaining live task and join all joined ids.
        for id in &live_ids {
            let _ = exec.cancel(*id);
        }
        for id in &detached_ids {
            let _ = exec.cancel(*id);
        }
        exec.poll();
        for id in live_ids {
            let outcome = exec.join(id);
            assert!(
                matches!(outcome, Some(JoinOutcome::Done(_) | JoinOutcome::Cancelled)),
                "every joined task settles exactly once"
            );
            assert_eq!(exec.join(id), None);
        }
        for waker in wakers {
            assert!(waker.is_stale());
            exec.release_waker(waker);
        }

        // Baseline resource check after every cycle.
        assert_eq!(total_drops.get(), total_spawned);
        assert_eq!(exec.next_deadline(), None);
        assert!(!exec.schedulable());
        let stats = exec.stats();
        assert_eq!(stats.spawned as usize, total_spawned);
        assert_eq!(stats.completed + stats.cancelled, stats.spawned);
        assert_eq!(stats.reaped, stats.spawned);
    }
}

#[test]
fn task_cancel_drains_ready_and_deadline_state_without_leaking_or_double_dropping() {
    let (clock, mut exec) = new_executor(4, 4);
    let drops = Rc::new(Cell::new(0));

    let s1 = exec
        .spawn({
            let g = DropCounter(Rc::clone(&drops));
            move |_| {
                let _keep = &g;
                Step::WaitDeadline { deadline: 100 }
            }
        })
        .expect("spawn s1");
    let s2 = exec
        .spawn({
            let g = DropCounter(Rc::clone(&drops));
            move |_| {
                let _keep = &g;
                Step::WaitDeadline { deadline: 300 }
            }
        })
        .expect("spawn s2");
    assert_eq!(exec.poll().ran, 2);
    assert_eq!(exec.next_deadline(), Some(100));

    // Cancelling earliest sleeper shifts next_deadline immediately to s2.
    exec.cancel(s1).expect("cancel s1");
    assert_eq!(drops.get(), 1);
    assert_eq!(exec.next_deadline(), Some(300));
    assert_eq!(exec.cancel(s1), Err(CancelError::NotLive));
    assert_eq!(exec.join(s1), Some(JoinOutcome::Cancelled));
    assert_eq!(exec.cancel(s1), Err(CancelError::InvalidId));
    assert_eq!(drops.get(), 1, "join does not double-drop");

    // Advancing past s1's old deadline does not trigger anything.
    clock.set(200);
    assert!(!exec.schedulable());
    assert_eq!(exec.poll().due, 0);

    // Cancelling s2 clears next_deadline completely.
    exec.cancel(s2).expect("cancel s2");
    assert_eq!(drops.get(), 2);
    assert_eq!(exec.next_deadline(), None);
    assert_eq!(exec.join(s2), Some(JoinOutcome::Cancelled));
    assert_eq!(drops.get(), 2);
}

// ---------------------------------------------------------------------------
// 3. Races
// ---------------------------------------------------------------------------

#[test]
fn wake_after_drop_of_task_and_executor_is_inert_and_never_notifies_armed_worker() {
    let (_clock, notify, mut exec) = new_notifying_executor(2, 4);

    // Subcase A: Task A settles and is reaped; Task B is waiting; worker arms sleep.
    let a = exec.spawn(|_| Step::Done { result: 1 }).expect("spawn a");
    let b = exec.spawn(|_| Step::Wait).expect("spawn b");
    let waker_a = exec.waker(a).expect("a waker");
    let waker_b = exec.waker(b).expect("b waker");

    assert_eq!(exec.poll().ran, 2);
    assert_eq!(exec.join(a), Some(JoinOutcome::Done(1)));
    assert!(waker_a.is_stale());
    assert_eq!(exec.state(b), Some(TaskState::Waiting));

    assert!(exec.prepare_sleep(), "worker arms sleep latch");
    // Stale wakes / cancels for dropped task A must NOT consume the armed latch
    // or call Notify::notify.
    waker_a.wake();
    waker_a.wake_by_ref();
    waker_a.cancel();
    assert_eq!(
        notify.count(),
        0,
        "stale wake-after-task-drop must not fire notifier"
    );

    // Because the latch was NOT stolen by stale wake A, a real wake on B still
    // notifies the armed worker exactly once.
    waker_b.wake();
    assert_eq!(
        notify.count(),
        1,
        "live wake still fires the intact armed latch"
    );
    assert_eq!(exec.poll().ran, 1);

    // Subcase B: Worker arms sleep, then executor is dropped.
    assert!(exec.prepare_sleep());
    drop(exec);
    assert!(waker_b.is_stale());
    waker_b.wake();
    waker_b.wake_by_ref();
    waker_b.cancel();
    assert_eq!(
        notify.count(),
        1,
        "wake-after-executor-drop must not fire notifier"
    );
}

#[test]
fn double_wake_coalesces_across_ready_waiting_and_sleeping_states() {
    let (_clock, mut exec) = new_executor(3, 8);
    let runs_ready = Rc::new(Cell::new(0));
    let runs_waiting = Rc::new(Cell::new(0));
    let runs_sleeping = Rc::new(Cell::new(0));

    let t_ready = exec
        .spawn({
            let r = Rc::clone(&runs_ready);
            move |_| {
                r.set(r.get() + 1);
                Step::Wait
            }
        })
        .expect("spawn ready");
    let t_waiting = exec
        .spawn({
            let r = Rc::clone(&runs_waiting);
            move |_| {
                r.set(r.get() + 1);
                Step::Wait
            }
        })
        .expect("spawn waiting");
    let t_sleeping = exec
        .spawn({
            let r = Rc::clone(&runs_sleeping);
            move |_| {
                r.set(r.get() + 1);
                Step::WaitDeadline { deadline: 5_000 }
            }
        })
        .expect("spawn sleeping");

    let w_ready = exec.waker(t_ready).expect("waker");
    let w_waiting = exec.waker(t_waiting).expect("waker");
    let w_sleeping = exec.waker(t_sleeping).expect("waker");

    // Double-wake while still Ready before first poll.
    w_ready.wake();
    w_ready.wake_by_ref();
    w_ready.clone().wake();
    w_ready.vtable().wake_by_ref(w_ready.state());

    let first = exec.poll();
    assert_eq!(
        first.ran, 3,
        "each task runs once despite pre-poll double wakes"
    );
    assert_eq!(runs_ready.get(), 1);
    assert_eq!(runs_waiting.get(), 1);
    assert_eq!(runs_sleeping.get(), 1);
    assert_eq!(exec.state(t_waiting), Some(TaskState::Waiting));
    assert_eq!(exec.state(t_sleeping), Some(TaskState::Sleeping));

    // Double-wake on Waiting and Sleeping tasks via multiple clones and vtable.
    for _ in 0..8 {
        w_waiting.wake();
        w_waiting.wake_by_ref();
        w_sleeping.wake();
        w_sleeping.vtable().wake(w_sleeping.state());
    }
    let second = exec.poll();
    assert_eq!(second.woken, 2, "one wake each for waiting and sleeping");
    assert_eq!(second.ran, 2, "double wakes coalesce to one run each");
    assert_eq!(runs_waiting.get(), 2);
    assert_eq!(runs_sleeping.get(), 2);
    assert_eq!(exec.poll().ran, 0, "no residual wake remains");
}

#[test]
fn wake_before_poll_and_wake_during_poll_never_lose_work() {
    let (clock, mut exec) = new_executor(4, 2);

    // Case 1: wake before poll on a Ready task does not duplicate or lose runs.
    let c1 = Rc::new(Cell::new(0));
    let t1 = exec
        .spawn({
            let c1 = Rc::clone(&c1);
            move |_| {
                c1.set(c1.get() + 1);
                Step::Wait
            }
        })
        .expect("spawn t1");
    let w1 = exec.waker(t1).expect("w1");
    w1.wake();
    assert_eq!(exec.poll().ran, 1);
    assert_eq!(c1.get(), 1);
    assert_eq!(exec.state(t1), Some(TaskState::Waiting));

    // Case 2: wake during poll before WaitDeadline (including u64::MAX deadline)
    // beats the sleep and requeues immediately.
    let c2 = Rc::new(Cell::new(0));
    let slot_w2: Rc<RefCell<Option<Waker>>> = Rc::new(RefCell::new(None));
    let t2 = exec
        .spawn({
            let c2 = Rc::clone(&c2);
            let slot_w2 = Rc::clone(&slot_w2);
            move |_| {
                let n = c2.get() + 1;
                c2.set(n);
                if n == 1 {
                    slot_w2.borrow().as_ref().expect("w2").wake();
                    Step::WaitDeadline { deadline: u64::MAX }
                } else {
                    Step::Done { result: n }
                }
            }
        })
        .expect("spawn t2");
    *slot_w2.borrow_mut() = Some(exec.waker(t2).expect("w2"));
    let outcome = exec.poll();
    assert_eq!(outcome.ran, 2, "early wake beats WaitDeadline(u64::MAX)");
    assert_eq!(exec.next_deadline(), None);
    assert_eq!(exec.join(t2), Some(JoinOutcome::Done(2)));

    // Case 3: clock at u64::MAX with deadline u64::MAX is due immediately.
    clock.set(u64::MAX);
    let c3 = Rc::new(Cell::new(0));
    let t3 = exec
        .spawn({
            let c3 = Rc::clone(&c3);
            move |_| {
                let n = c3.get() + 1;
                c3.set(n);
                if n == 1 {
                    Step::WaitDeadline { deadline: u64::MAX }
                } else {
                    Step::Done { result: n }
                }
            }
        })
        .expect("spawn t3");
    assert_eq!(exec.poll().ran, 2);
    assert_eq!(exec.join(t3), Some(JoinOutcome::Done(2)));

    exec.cancel(t1).expect("cancel t1");
    assert_eq!(exec.join(t1), Some(JoinOutcome::Cancelled));
}

#[test]
fn concurrent_local_and_remote_wake_routing_with_sleep_handshake() {
    let (_clock, notify, mut exec) = new_notifying_executor(16, 4);
    let drops = Arc::new(AtomicUsize::new(0));

    // Spawn 8 tasks: each alternates local self-wakes (ctx.wake) and external
    // waits driven by remote threads, plus 4 tasks that get remotely cancelled.
    let mut active_ids = Vec::new();
    let mut active_wakers = Vec::new();
    let mut cancel_ids = Vec::new();
    let mut cancel_wakers = Vec::new();

    for i in 0..8u64 {
        let g = AtomicDropCounter(Arc::clone(&drops));
        let mut stage = 0u64;
        let id = exec
            .spawn(move |ctx| {
                let _keep = &g;
                stage += 1;
                match stage {
                    1 => {
                        // Local self-wake routed via TaskCtx::wake while remote
                        // thread also wakes concurrently.
                        ctx.wake();
                        Step::Wait
                    }
                    2 => Step::Wait,
                    3 => {
                        ctx.wake();
                        Step::WaitDeadline { deadline: u64::MAX }
                    }
                    4 => Step::Wait,
                    _ => Step::Done { result: i },
                }
            })
            .expect("spawn active");
        active_wakers.push(exec.waker(id).expect("waker"));
        active_ids.push(id);
    }

    for _ in 0..4 {
        let g = AtomicDropCounter(Arc::clone(&drops));
        let id = exec
            .spawn(move |_| {
                let _keep = &g;
                Step::Wait
            })
            .expect("spawn cancel target");
        cancel_wakers.push(exec.waker(id).expect("waker"));
        cancel_ids.push(id);
    }

    // Drive initial polls until all tasks settle into Waiting or Ready.
    let start_barrier = Arc::new(Barrier::new(3));
    let done = Arc::new(AtomicBool::new(false));
    let (wave2_tx, wave2_rx) = mpsc::channel::<()>();

    std::thread::scope(|scope| {
        // Remote thread 1: wakes active tasks in wave 1, then waits for worker
        // handshake before wave 2.
        let b1 = Arc::clone(&start_barrier);
        let w1 = active_wakers.clone();
        scope.spawn(move || {
            b1.wait();
            for w in &w1 {
                w.wake_by_ref();
            }
            wave2_rx.recv().expect("wave 2 signal");
            for w in &w1 {
                w.wake_by_ref();
            }
        });

        // Remote thread 2: fires duplicate wakes on active tasks and cancels
        // cancel_wakers concurrently.
        let b2 = Arc::clone(&start_barrier);
        let w2 = active_wakers.clone();
        let cw = cancel_wakers.clone();
        let done_flag = Arc::clone(&done);
        scope.spawn(move || {
            b2.wait();
            for w in &w2 {
                w.wake_by_ref();
            }
            for w in &cw {
                w.cancel();
            }
            while !done_flag.load(Ordering::SeqCst) {
                for w in &w2 {
                    w.wake_by_ref();
                }
                std::thread::yield_now();
            }
        });

        // Worker thread coordinates waves deterministically without sleeps.
        start_barrier.wait();
        let mut signalled_wave2 = false;
        loop {
            exec.poll();
            let all_settled = active_ids
                .iter()
                .all(|&id| exec.state(id) == Some(TaskState::Completed))
                && cancel_ids
                    .iter()
                    .all(|&id| exec.state(id) == Some(TaskState::Cancelled));
            if all_settled {
                break;
            }
            if !signalled_wave2 && exec.prepare_sleep() {
                signalled_wave2 = true;
                wave2_tx.send(()).expect("trigger wave 2");
            } else if !signalled_wave2 {
                // If thread 2 kept waking, still release thread 1 once wave 1 ran.
                signalled_wave2 = true;
                wave2_tx.send(()).expect("trigger wave 2");
            }
        }
        done.store(true, Ordering::SeqCst);
    });

    // Drain any final stale notifications from thread 2 before checking baseline.
    exec.poll();
    for (i, id) in active_ids.into_iter().enumerate() {
        assert_eq!(exec.join(id), Some(JoinOutcome::Done(i as u64)));
    }
    for id in cancel_ids {
        assert_eq!(exec.join(id), Some(JoinOutcome::Cancelled));
    }
    for w in active_wakers.into_iter().chain(cancel_wakers) {
        assert!(w.is_stale());
        exec.release_waker(w);
    }
    assert_eq!(drops.load(Ordering::SeqCst), 12);
    assert_eq!(exec.next_deadline(), None);
    assert!(!exec.schedulable());
    // Notify may have fired 0 or more times depending on thread interleaving,
    // and now that everything settled, armed sleep must succeed cleanly.
    let before = notify.count();
    assert!(exec.prepare_sleep());
    assert_eq!(notify.count(), before);
}

#[test]
fn seeded_deterministic_interleaving_matrix_fault_injection() {
    #[derive(Clone, Copy, PartialEq, Eq, Debug)]
    enum OracleState {
        Live,
        Completed(u64),
        Cancelled,
    }

    struct OracleEntry {
        state: OracleState,
        detached: bool,
        waker: Waker,
    }

    let (clock, notify, mut exec) = new_notifying_executor(8, 3);
    let mut rng = SeededRng::new(0x5EED_0184_F001_CAFE);
    let drops = Rc::new(Cell::new(0));
    let mut live_oracle: BTreeMap<TaskId, OracleEntry> = BTreeMap::new();
    let mut stale_wakers: Vec<Waker> = Vec::new();
    let mut total_spawned = 0usize;
    let mut next_result = 1u64;

    for _step in 0..4_000 {
        let action = rng.gen_range(10);
        match action {
            0..=2 => {
                // Spawn a task with varied behavior (including injected panics).
                let behavior = rng.gen_range(6);
                let res_val = next_result;
                next_result += 1;
                let dl = clock.now().saturating_add((rng.gen_range(50) as u64) * 5);
                let guard = DropCounter(Rc::clone(&drops));
                let mut polls_left = rng.gen_range(3) + 1;
                let spawned = exec.spawn(move |ctx| {
                    let _keep = &guard;
                    if ctx.cancel_requested() {
                        return Step::Cancelled;
                    }
                    match behavior {
                        0 => Step::Done { result: res_val },
                        1 => {
                            polls_left -= 1;
                            if polls_left == 0 {
                                Step::Done { result: res_val }
                            } else {
                                Step::Wait
                            }
                        }
                        2 => {
                            polls_left -= 1;
                            if polls_left == 0 {
                                Step::Done { result: res_val }
                            } else {
                                Step::WaitDeadline { deadline: dl }
                            }
                        }
                        3 => {
                            polls_left -= 1;
                            if polls_left == 0 {
                                Step::Done { result: res_val }
                            } else {
                                Step::Yield
                            }
                        }
                        4 => {
                            polls_left -= 1;
                            if polls_left == 0 {
                                Step::Done { result: res_val }
                            } else {
                                ctx.wake();
                                Step::Wait
                            }
                        }
                        _ => panic!("seeded injected panic"),
                    }
                });
                match spawned {
                    Ok(id) => {
                        total_spawned += 1;
                        let waker = exec.waker(id).expect("freshly spawned task has waker");
                        live_oracle.insert(
                            id,
                            OracleEntry {
                                state: OracleState::Live,
                                detached: false,
                                waker,
                            },
                        );
                    }
                    Err(AdmissionError::PoolFull) => {
                        // Rejected spawn drops its closure immediately; count stays exact.
                        total_spawned += 1;
                        assert_eq!(
                            live_oracle.len(),
                            8,
                            "PoolFull only when all 8 slots occupied"
                        );
                    }
                    Err(other) => panic!("unexpected admission error: {other:?}"),
                }
            }
            3..=4 => {
                // Poll (catching any injected panic and verifying executor integrity).
                let _ = catch_unwind(AssertUnwindSafe(|| exec.poll()));
                // Reconcile oracle with executor states.
                let ids: Vec<TaskId> = live_oracle.keys().copied().collect();
                for id in ids {
                    let entry = live_oracle.get_mut(&id).expect("tracked");
                    match exec.state(id) {
                        None => {
                            // Must have been detached and auto-reaped!
                            assert!(entry.detached, "joined slot {id} vanished without join");
                            assert!(entry.waker.is_stale());
                            let removed = live_oracle.remove(&id).expect("remove");
                            if stale_wakers.len() < 32 {
                                stale_wakers.push(removed.waker);
                            }
                        }
                        Some(TaskState::Completed) => {
                            entry.state = OracleState::Completed(0);
                            assert!(entry.waker.is_stale());
                        }
                        Some(TaskState::Cancelled) => {
                            entry.state = OracleState::Cancelled;
                            assert!(entry.waker.is_stale());
                        }
                        Some(state) => {
                            assert!(state.is_live());
                            assert_ne!(
                                state,
                                TaskState::Running,
                                "no task may remain wedged in Running after poll/unwind"
                            );
                        }
                    }
                }
            }
            5 => {
                // Remote wake or cancel on a tracked task.
                if !live_oracle.is_empty() {
                    let idx = rng.gen_range(live_oracle.len());
                    let (&_id, entry) = live_oracle.iter().nth(idx).expect("nth");
                    if rng.gen_range(3) == 0 {
                        entry.waker.cancel();
                    } else {
                        entry.waker.wake_by_ref();
                    }
                }
            }
            6 => {
                // Direct cancel or drop_interest on a tracked task.
                if !live_oracle.is_empty() {
                    let idx = rng.gen_range(live_oracle.len());
                    let id = *live_oracle.keys().nth(idx).expect("nth");
                    if rng.gen_range(2) == 0 {
                        let res = exec.cancel(id);
                        let entry = live_oracle.get_mut(&id).expect("entry");
                        if entry.state == OracleState::Live {
                            assert_eq!(res, Ok(()));
                            if entry.detached {
                                assert_eq!(exec.state(id), None);
                                let removed = live_oracle.remove(&id).expect("remove");
                                if stale_wakers.len() < 32 {
                                    stale_wakers.push(removed.waker);
                                }
                            } else {
                                entry.state = OracleState::Cancelled;
                                assert_eq!(exec.state(id), Some(TaskState::Cancelled));
                            }
                        } else {
                            assert_eq!(res, Err(CancelError::NotLive));
                        }
                    } else {
                        exec.drop_interest(id);
                        let entry = live_oracle.get_mut(&id).expect("entry");
                        entry.detached = true;
                        if entry.state != OracleState::Live {
                            assert_eq!(exec.state(id), None);
                            let removed = live_oracle.remove(&id).expect("remove");
                            if stale_wakers.len() < 32 {
                                stale_wakers.push(removed.waker);
                            }
                        }
                    }
                }
            }
            7 => {
                // Join a settled task (or probe a live one).
                if !live_oracle.is_empty() {
                    let idx = rng.gen_range(live_oracle.len());
                    let id = *live_oracle.keys().nth(idx).expect("nth");
                    let outcome = exec.join(id);
                    let entry = live_oracle.get(&id).expect("entry");
                    match entry.state {
                        OracleState::Live => assert_eq!(outcome, None),
                        OracleState::Completed(_) => {
                            assert!(matches!(outcome, Some(JoinOutcome::Done(_))));
                            let removed = live_oracle.remove(&id).expect("remove");
                            if stale_wakers.len() < 32 {
                                stale_wakers.push(removed.waker);
                            }
                        }
                        OracleState::Cancelled => {
                            assert_eq!(outcome, Some(JoinOutcome::Cancelled));
                            let removed = live_oracle.remove(&id).expect("remove");
                            if stale_wakers.len() < 32 {
                                stale_wakers.push(removed.waker);
                            }
                        }
                    }
                }
            }
            8 => {
                // Advance clock and check sleep handshake consistency.
                clock.advance((rng.gen_range(30) as u64) * 5);
                if exec.prepare_sleep() {
                    assert!(!exec.schedulable());
                    // Fire stale wakers while armed: must NEVER notify!
                    let before = notify.count();
                    for w in &stale_wakers {
                        assert!(w.is_stale());
                        w.wake_by_ref();
                        w.cancel();
                    }
                    assert_eq!(
                        notify.count(),
                        before,
                        "stale wakers must never notify armed worker"
                    );
                }
            }
            _ => {
                // Fire stale wakers at arbitrary times.
                for w in &stale_wakers {
                    assert!(w.is_stale());
                    w.wake_by_ref();
                    w.cancel();
                }
            }
        }
    }

    // Teardown all remaining live/settled tasks and verify full baseline recovery.
    let remaining: Vec<TaskId> = live_oracle.keys().copied().collect();
    for id in &remaining {
        let _ = exec.cancel(*id);
    }
    let _ = catch_unwind(AssertUnwindSafe(|| exec.poll()));
    for id in remaining {
        let entry = live_oracle.remove(&id).expect("entry");
        if !entry.detached {
            assert!(exec.join(id).is_some());
        }
        exec.release_waker(entry.waker);
    }
    for w in stale_wakers {
        exec.release_waker(w);
    }
    assert_eq!(drops.get(), total_spawned, "exact 1:1 drop accounting");
    assert_eq!(exec.next_deadline(), None);
    assert!(!exec.schedulable());
    let stats = exec.stats();
    assert_eq!(stats.completed + stats.cancelled, stats.spawned);
    assert_eq!(stats.reaped, stats.spawned);
}

// ---------------------------------------------------------------------------
// 4. Capacity exhaustion
// ---------------------------------------------------------------------------

#[test]
fn capacity_exhaustion_returns_typed_error_and_recovers_on_reap() {
    assert_eq!(Config::new(0, 1), Err(ConfigError::ZeroCapacity));
    assert_eq!(Config::new(1, 0), Err(ConfigError::ZeroBudget));

    let (_clock, mut exec) = new_executor(4, 4);
    let rejected_drops = Rc::new(Cell::new(0));

    let ready = exec.spawn(|_| Step::Wait).expect("slot 0");
    let waiting = exec.spawn(|_| Step::Wait).expect("slot 1");
    let sleeping = exec
        .spawn(|_| Step::WaitDeadline { deadline: 1_000 })
        .expect("slot 2");
    let done = exec.spawn(|_| Step::Done { result: 10 }).expect("slot 3");

    // Pool is full: repeated spawns return typed PoolFull without blocking,
    // panicking, mutating stats, or leaking the rejected closure.
    for _ in 0..32 {
        let g = DropCounter(Rc::clone(&rejected_drops));
        assert_eq!(
            exec.spawn(move |_| {
                let _keep = &g;
                Step::Done { result: 0 }
            }),
            Err(AdmissionError::PoolFull)
        );
    }
    assert_eq!(rejected_drops.get(), 32);
    assert_eq!(exec.stats().spawned, 4);

    // Poll: done completes (still occupies its slot until joined), others wait/sleep.
    assert_eq!(exec.poll().ran, 4);
    assert_eq!(exec.spawn(|_| Step::Wait), Err(AdmissionError::PoolFull));

    // Free slot 3 via join -> exactly one new task fits.
    assert_eq!(exec.join(done), Some(JoinOutcome::Done(10)));
    let reused = exec.spawn(|_| Step::Done { result: 20 }).expect("reused");
    assert_eq!(exec.spawn(|_| Step::Wait), Err(AdmissionError::PoolFull));

    // Free remaining slots via drop_interest + cancel and confirm full recovery.
    exec.poll();
    exec.drop_interest(reused);
    exec.cancel(ready).expect("cancel ready");
    exec.drop_interest(ready);
    exec.cancel(waiting).expect("cancel waiting");
    assert_eq!(exec.join(waiting), Some(JoinOutcome::Cancelled));
    exec.drop_interest(sleeping);
    exec.cancel(sleeping).expect("cancel sleeping");

    let mut fresh = Vec::new();
    for i in 0..4u64 {
        fresh.push(
            exec.spawn(move |_| Step::Done { result: i })
                .expect("fresh"),
        );
    }
    assert_eq!(exec.spawn(|_| Step::Wait), Err(AdmissionError::PoolFull));
    assert_eq!(exec.poll().ran, 4);
    for (i, id) in fresh.into_iter().enumerate() {
        assert_eq!(exec.join(id), Some(JoinOutcome::Done(i as u64)));
    }
}

#[test]
fn multi_word_bitmap_capacity_boundary_and_saturation() {
    // 130 slots span 3 AtomicU64 hint words (0..64, 64..128, 128..130).
    const CAP: u16 = 130;
    let (_clock, mut exec) = new_executor(CAP, 7);
    let mut ids = Vec::with_capacity(CAP as usize);
    let mut wakers = Vec::with_capacity(CAP as usize);

    for i in 0..u64::from(CAP) {
        let mut armed = false;
        let id = exec
            .spawn(move |_| {
                if !armed {
                    armed = true;
                    Step::Wait
                } else {
                    Step::Done { result: i }
                }
            })
            .expect("admit within 130-slot capacity");
        wakers.push(exec.waker(id).expect("waker"));
        ids.push(id);
    }
    assert_eq!(exec.spawn(|_| Step::Wait), Err(AdmissionError::PoolFull));

    // Poll with budget=7 until all 130 tasks enter Waiting.
    let mut entered = 0u64;
    while exec.schedulable() {
        entered += exec.poll().ran;
    }
    assert_eq!(entered, u64::from(CAP));

    // Wake all 130 slots in reverse order (hitting word 2 bits first).
    for w in wakers.iter().rev() {
        w.wake_by_ref();
    }
    let mut finished = 0u64;
    while exec.schedulable() {
        finished += exec.poll().ran;
    }
    assert_eq!(finished, u64::from(CAP));

    for (i, id) in ids.into_iter().enumerate() {
        assert_eq!(exec.join(id), Some(JoinOutcome::Done(i as u64)));
    }
    assert_eq!(exec.stats().reaped, u64::from(CAP));
    assert!(!exec.schedulable());
}
