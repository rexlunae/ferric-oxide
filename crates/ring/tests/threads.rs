//! Both sides of a ring on separate threads: entries arrive complete and in order, and the
//! need-wakeup protocol loses no wakeup.
//!
//! The bounded race tests at the end align a notifier against a waiter starting to sleep in both
//! directions (an empty-ring push and a full-ring pop) and fail on a lost wake-up within a
//! timeout instead of hanging.

use std::sync::atomic::AtomicU64;
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use ferric_ring::notify::Sleep;
use ferric_ring::queue::PushError;
use ferric_ring::{Consumer, Layout, Producer, Sqe};

const COUNT: u64 = 200_000;

fn memory(layout: &Layout) -> Vec<AtomicU64> {
    (0..layout.words()).map(|_| AtomicU64::new(0)).collect()
}

/// An SQE whose every field follows from `i`, so a torn or stale entry shows.
fn sqe(i: u64) -> Sqe {
    Sqe::write(
        i as u32,
        i.rotate_left(17),
        !i,
        (i as u32).wrapping_mul(3),
        i,
    )
}

#[test]
fn entries_cross_threads_whole_and_in_order() {
    let layout = Layout::new(16, 0).expect("valid");
    let mem = memory(&layout);
    let mem = &mem[..];
    thread::scope(|s| {
        s.spawn(|| {
            let mut tx = Producer::<Sqe>::new(layout.sq());
            let mut i = 0;
            while i < COUNT {
                match tx.push(mem, &sqe(i)) {
                    Ok(()) => i += 1,
                    Err(PushError::Full) => thread::yield_now(),
                    Err(err) => panic!("{err}"),
                }
            }
        });
        let mut rx = Consumer::<Sqe>::new(layout.sq());
        let mut i = 0;
        while i < COUNT {
            match rx.pop(mem).expect("valid") {
                Some(got) => {
                    assert_eq!(got, sqe(i));
                    i += 1;
                }
                None => thread::yield_now(),
            }
        }
    });
}

#[test]
fn no_wakeup_is_lost() {
    let layout = Layout::new(8, 0).expect("valid");
    let mem = memory(&layout);
    let mem = &mem[..];
    // The channel stands in for the kernel's event: a wakeup is one message.
    let (wake, woken) = mpsc::channel::<()>();
    thread::scope(|s| {
        s.spawn(move || {
            let mut tx = Producer::<Sqe>::new(layout.sq());
            for i in 0..COUNT / 10 {
                loop {
                    match tx.push(mem, &Sqe::nop(i)) {
                        Ok(()) => break,
                        Err(PushError::Full) => thread::yield_now(),
                        Err(err) => panic!("{err}"),
                    }
                }
                if tx.needs_wakeup(mem).expect("in bounds") {
                    wake.send(()).expect("consumer alive");
                }
            }
        });
        let mut rx = Consumer::<Sqe>::new(layout.sq());
        let mut next = 0;
        let mut sleeps = 0u64;
        while next < COUNT / 10 {
            if let Some(got) = rx.pop(mem).expect("valid") {
                assert_eq!(got.user_data, next);
                next += 1;
                continue;
            }
            if rx.prepare_sleep(mem).expect("valid") == Sleep::Sleep {
                // A lost wakeup leaves the consumer asleep with entries pending.
                woken
                    .recv_timeout(Duration::from_secs(10))
                    .expect("a wakeup for every sleep with entries to come");
                rx.woken(mem).expect("in bounds");
                sleeps += 1;
            }
        }
        // Stale wakeups from before a Retry may be left over; they are harmless.
        while woken.try_recv().is_ok() {}
        assert!(sleeps <= COUNT / 10);
    });
}

/// The kernel's `Enter` coordination: a waiter sleeps under a lock while SQEs are in flight
/// and too few completions are pending ([`wait_done`]), and a submitter that counts a chain
/// and then fails to consume it takes it out again. The [`Drained`] that `end` returns is
/// what the submitter wakes the waiter on; without it the waiter would sleep for ever.
#[test]
fn a_failed_submission_wakes_a_waiter() {
    use std::sync::{Arc, Condvar, Mutex};

    use ferric_ring::notify::{InFlight, wait_done};

    for _ in 0..1000 {
        let state = Arc::new((Mutex::new(InFlight::new()), Condvar::new()));
        state.0.lock().unwrap().start(3);
        let (done_tx, done_rx) = mpsc::channel();
        let waiter = {
            let state = Arc::clone(&state);
            thread::spawn(move || {
                let (lock, completed) = &*state;
                let mut work = lock.lock().unwrap();
                // One completion wanted, none pending.
                while !wait_done(0, 1, work.get()) {
                    work = completed.wait(work).unwrap();
                }
                done_tx.send(()).unwrap();
            })
        };
        thread::yield_now();
        // The consumption failed: the chain is taken out of the count.
        let drained = state.0.lock().unwrap().end(3);
        if drained.is_some() {
            state.1.notify_all();
        }
        done_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("the waiter was woken");
        waiter.join().unwrap();
    }
}

mod bounded_wait_notify_race {
    //! Bounded regression tests for the need-wakeup handshake (issue #275): a waiter that
    //! publishes [`NEED_WAKEUP`](ferric_ring::notify::NEED_WAKEUP), fences and re-checks the
    //! queue must not sleep when the other side advances the queue and then checks the flag.
    //! If either side misses the other's store, the wake-up is lost and the waiter would hang.
    //!
    //! Two races run on host threads, each for [`ROUNDS`] iterations:
    //!
    //! 1. **Empty ring: push vs. wait.** A producer publishes one SQE while a consumer starts to
    //!    wait with [`Consumer::prepare_sleep`]. The producer checks [`Producer::needs_wakeup`]
    //!    and sends one wake-up over an `mpsc` channel when the flag is set. A consumer that
    //!    decides to sleep waits with `recv_timeout`, so a lost wake-up fails in bounded time
    //!    instead of hanging.
    //! 2. **Full ring: pop vs. wait.** The producer finds the ring full and starts waiting for a
    //!    slot while the consumer pops one entry. `ferric-ring`'s public protocol waits for
    //!    entries, so this race applies the same [`Consumer::prepare_sleep`] /
    //!    [`Producer::needs_wakeup`] pair to a role-swapped [`QueueLayout`] whose `tail` is the
    //!    queue's real `head` word: the waiting producer re-checks the head, and the popping
    //!    consumer releases it and then calls `needs_wakeup`. Both directions therefore run the
    //!    crate's own store/fence/load sequence.
    //!
    //! Atomics align the start of every round, and a deterministic varying spin delay sweeps the
    //! window between the two handshakes. A lost wake-up reports the round and the queue words
    //! observed when the waiter gave up.

    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
    use std::sync::{Mutex, MutexGuard, PoisonError};
    use std::thread;
    use std::time::{Duration, Instant};

    use ferric_ring::abi::QueueLayout;
    use ferric_ring::notify::Sleep;
    use ferric_ring::queue::PushError;
    use ferric_ring::{Consumer, Layout, Producer, Sqe};

    use super::{memory, sqe};

    /// Rounds per race; enough overlap to exercise the race without slowing CI down.
    const ROUNDS: usize = 50_000;
    /// Bound on one sleep waiting for a wake-up.
    const WAKE_TIMEOUT: Duration = Duration::from_secs(5);
    /// Bound on waiting for the other thread to reach an alignment point.
    const ALIGN_TIMEOUT: Duration = Duration::from_secs(10);

    /// The races need both threads on a CPU at once, so they run one at a time.
    static SERIAL: Mutex<()> = Mutex::new(());

    fn serial() -> MutexGuard<'static, ()> {
        SERIAL.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Spins until `counter >= target`, panicking with `what` after [`ALIGN_TIMEOUT`].
    fn wait_for(counter: &AtomicUsize, target: usize, what: &str, round: usize) {
        let deadline = Instant::now() + ALIGN_TIMEOUT;
        let mut spins = 0u32;
        loop {
            if counter.load(Ordering::SeqCst) >= target {
                return;
            }
            if spins & 63 == 0 {
                assert!(
                    Instant::now() < deadline,
                    "timed out after {ALIGN_TIMEOUT:?} waiting for {what} in round {round} \
                     (counter at {}, wanted {target})",
                    counter.load(Ordering::SeqCst)
                );
                thread::yield_now();
            } else {
                core::hint::spin_loop();
            }
            spins = spins.wrapping_add(1);
        }
    }

    /// A deterministic, varying spin delay so the two handshakes overlap differently each round.
    fn race_delay(round: usize) {
        // xorshift seeded from the round; the sweep includes zero and occasional yields.
        let mut state = (round as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1;
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        for _ in 0..(state % 128) {
            core::hint::spin_loop();
        }
        if round.is_multiple_of(97) {
            thread::yield_now();
        }
    }

    /// Waits for the wake-up tagged `round`, ignoring stale wake-ups from earlier rounds.
    ///
    /// Panics with `diagnose()` if no wake-up arrives within [`WAKE_TIMEOUT`] or the notifier
    /// ends.
    fn await_wake(wake: &Receiver<usize>, round: usize, diagnose: impl Fn() -> String) {
        let deadline = Instant::now() + WAKE_TIMEOUT;
        loop {
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                panic!(
                    "lost wake-up in round {round}: no notification within {WAKE_TIMEOUT:?}; {}",
                    diagnose()
                );
            };
            match wake.recv_timeout(remaining) {
                Ok(woken) if woken == round => return,
                // A wake-up left over from an earlier round.
                Ok(_) => {}
                Err(RecvTimeoutError::Timeout) => panic!(
                    "lost wake-up in round {round}: no notification within {WAKE_TIMEOUT:?}; {}",
                    diagnose()
                ),
                Err(RecvTimeoutError::Disconnected) => panic!(
                    "lost wake-up in round {round}: the notifier ended before waking the waiter; {}",
                    diagnose()
                ),
            }
        }
    }

    /// The role-swapped view of `sq` whose `tail` is the real consumer's `head` word, so a
    /// [`Consumer::prepare_sleep`] on it waits for a freed slot rather than a published entry.
    fn free_slots_view(sq: QueueLayout) -> QueueLayout {
        QueueLayout {
            tail: sq.head,
            head: sq.tail,
            flags: sq.flags,
            base: sq.base,
            entries: sq.entries,
        }
    }

    #[test]
    fn bounded_empty_ring_push_vs_wait_race() {
        let _serial = serial();
        let layout = Layout::new(1, 0).expect("valid");
        let mem = memory(&layout);
        let mem = &mem[..];
        let (wake_tx, wake_rx) = mpsc::channel::<usize>();
        let round_started = AtomicUsize::new(0);
        let producer_done = AtomicUsize::new(0);
        thread::scope(|scope| {
            scope.spawn(|| {
                let mut producer = Producer::<Sqe>::new(layout.sq());
                for round in 1..=ROUNDS {
                    wait_for(
                        &round_started,
                        round,
                        "the consumer to start waiting",
                        round,
                    );
                    race_delay(round);
                    producer
                        .push(mem, &sqe(round as u64))
                        .expect("the ring is empty when the round starts");
                    if producer.needs_wakeup(mem).expect("flags word exists")
                        && wake_tx.send(round).is_err()
                    {
                        panic!("the consumer ended before round {round}");
                    }
                    producer_done.store(round, Ordering::SeqCst);
                }
            });
            let mut consumer = Consumer::<Sqe>::new(layout.sq());
            for round in 1..=ROUNDS {
                // The previous round's handshake must be over before the next item is
                // published, so a stale wake-up cannot hide a lost one.
                if round > 1 {
                    wait_for(
                        &producer_done,
                        round - 1,
                        "the producer to finish a round",
                        round - 1,
                    );
                }
                while wake_rx.try_recv().is_ok() {}
                round_started.store(round, Ordering::SeqCst);
                loop {
                    if let Some(got) = consumer.pop(mem).expect("valid ring") {
                        assert_eq!(got, sqe(round as u64), "entry in round {round}");
                        break;
                    }
                    match consumer.prepare_sleep(mem).expect("valid ring") {
                        Sleep::Retry => continue,
                        Sleep::Sleep => {
                            await_wake(&wake_rx, round, || {
                                let pending = consumer.pending(mem).expect("valid ring");
                                let flags = mem[layout.sq().flags].load(Ordering::SeqCst);
                                format!(
                                    "pending={pending}, round_started={}, producer_done={}, \
                                     flags={flags:#x}",
                                    round_started.load(Ordering::SeqCst),
                                    producer_done.load(Ordering::SeqCst),
                                )
                            });
                            consumer.woken(mem).expect("flags word exists");
                        }
                    }
                }
            }
        });
    }

    #[test]
    fn bounded_full_ring_pop_vs_wait_race() {
        let _serial = serial();
        let layout = Layout::new(1, 0).expect("valid");
        let sq = layout.sq();
        let free_view = free_slots_view(sq);
        let mem = memory(&layout);
        let mem = &mem[..];
        let (wake_tx, wake_rx) = mpsc::channel::<usize>();
        let attempting = AtomicUsize::new(0);
        let consumer_done = AtomicUsize::new(0);
        thread::scope(|scope| {
            let producer_thread = {
                // mpsc::Receiver is not Sync, so the producer thread owns it.
                let attempting = &attempting;
                let consumer_done = &consumer_done;
                move || {
                    for round in 1..=ROUNDS {
                        if round > 1 {
                            wait_for(
                                consumer_done,
                                round - 1,
                                "the consumer to free the slot",
                                round - 1,
                            );
                        }
                        // Reset the queue for a full ring with one entry and a fresh waiter whose
                        // private index starts at zero.
                        mem[sq.tail].store(0, Ordering::SeqCst);
                        mem[sq.head].store(0, Ordering::SeqCst);
                        mem[sq.flags].store(0, Ordering::SeqCst);
                        while wake_rx.try_recv().is_ok() {}
                        let mut producer = Producer::<Sqe>::new(sq);
                        let waiter = Consumer::<Sqe>::new(free_view);
                        let first = sqe(round as u64 * 2);
                        let second = sqe(round as u64 * 2 + 1);
                        producer.push(mem, &first).expect("reset ring has room");
                        match producer.push(mem, &second) {
                            Err(PushError::Full) => {}
                            other => {
                                panic!("full ring accepted a push in round {round}: {other:?}")
                            }
                        }
                        // Signal the consumer to race its pop with our wait handshake.
                        attempting.store(round, Ordering::SeqCst);
                        loop {
                            match waiter.prepare_sleep(mem).expect("valid ring") {
                                Sleep::Retry => {
                                    producer
                                        .push(mem, &second)
                                        .expect("the consumer freed a slot");
                                    break;
                                }
                                Sleep::Sleep => {
                                    await_wake(&wake_rx, round, || {
                                        let head = mem[sq.head].load(Ordering::SeqCst);
                                        let tail = mem[sq.tail].load(Ordering::SeqCst);
                                        let flags = mem[sq.flags].load(Ordering::SeqCst);
                                        format!(
                                            "head={head}, tail={tail}, flags={flags:#x}, \
                                         attempting={}, consumer_done={}",
                                            attempting.load(Ordering::SeqCst),
                                            consumer_done.load(Ordering::SeqCst),
                                        )
                                    });
                                    waiter.woken(mem).expect("flags word exists");
                                    match producer.push(mem, &second) {
                                        Ok(()) => break,
                                        Err(PushError::Full) => {}
                                        Err(err) => {
                                            panic!("push after wake in round {round}: {err:?}")
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            };
            scope.spawn(producer_thread);

            for round in 1..=ROUNDS {
                wait_for(
                    &attempting,
                    round,
                    "the producer to start waiting on the full ring",
                    round,
                );
                race_delay(round);
                let mut consumer = Consumer::<Sqe>::new(sq);
                let notifier = Producer::<Sqe>::new(free_view);
                let got = consumer
                    .pop(mem)
                    .expect("valid ring")
                    .expect("the ring is full when the round starts");
                assert_eq!(got, sqe(round as u64 * 2), "entry in round {round}");
                if notifier.needs_wakeup(mem).expect("flags word exists")
                    && wake_tx.send(round).is_err()
                {
                    panic!("the producer ended before round {round}");
                }
                consumer_done.store(round, Ordering::SeqCst);
            }
        });
    }
}
