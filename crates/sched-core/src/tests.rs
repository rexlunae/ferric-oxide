//! Deterministic accounting and competing-task models; no timing assumptions.

use super::*;
#[cfg(feature = "alloc")]
use crate::runqueue::{EntityId, FairEntity, FairRunQueue, ReweightOutcome, RunQueueError};
use crate::wakeup::{CpuId, WakeupRoute, drain_remote, forward_wakeups, wakeup_route};
use std::{cell::RefCell, vec, vec::Vec};

extern crate std;

fn running_clock(total_weight: u64) -> FairClock {
    let mut clock = FairClock::new();
    clock.set_weight(0, total_weight);
    clock.set_activity(0, CpuActivity::Running);
    clock
}

fn normal() -> Weight {
    Weight::for_priority(20).unwrap()
}

fn active(weight: Weight) -> FairState {
    let mut task = FairState::new();
    task.activate(VirtualTime::ZERO, weight);
    task
}

#[cfg(feature = "alloc")]
fn deadline_for(runtime: VirtualTime, remaining: Duration, weight: Weight) -> VirtualTime {
    let virtual_slice = remaining.as_nanos() * NORMAL_WEIGHT / u128::from(weight.get());
    VirtualTime::new(runtime.get().saturating_add(virtual_slice))
}

#[test]
fn priorities_are_nonzero_ordered_and_out_of_range_is_rejected() {
    assert_eq!(normal().get(), 1024);
    let mut previous = u64::MAX;
    for priority in 0..40 {
        let weight = Weight::for_priority(priority).unwrap().get();
        assert!(weight < previous && weight > 0);
        previous = weight;
    }
    assert!(Weight::for_priority(40).is_none());
    assert!(Weight::for_priority(usize::MAX).is_none());
}

#[test]
fn real_elapsed_time_is_independent_of_interrupt_cadence() {
    let mut task = active(normal());
    // The PIT is roughly 4.06 ms, not the old 2.25 ms conversion constant.
    let interval = Duration::from_nanos(4_060_000);
    task.account(interval, normal(), ScheduleReason::Preempt);
    assert_eq!(task.runtime().get(), interval.as_nanos());
    assert_eq!(task.remaining(), BASE_SLICE - interval);
}

#[test]
fn short_events_preserve_unconsumed_service_and_deadline() {
    for reason in [
        ScheduleReason::Preempt,
        ScheduleReason::Wake,
        ScheduleReason::Block,
        ScheduleReason::Reconsider,
    ] {
        let mut task = active(normal());
        let deadline = task.deadline();
        task.account(Duration::from_nanos(1), normal(), reason);
        assert_eq!(task.runtime(), VirtualTime::new(1));
        assert_eq!(task.remaining(), BASE_SLICE - Duration::from_nanos(1));
        assert_eq!(task.deadline(), deadline);
    }
}

#[test]
fn explicit_yield_forfeits_remaining_service_even_after_a_long_interval() {
    for elapsed in [
        Duration::ZERO,
        Duration::from_millis(1),
        Duration::from_millis(19),
    ] {
        let mut task = active(normal());
        task.account(elapsed, normal(), ScheduleReason::Yield);
        assert_eq!(task.runtime().get(), BASE_SLICE.as_nanos());
        assert_eq!(task.remaining(), BASE_SLICE);
        assert_eq!(task.deadline().get(), 2 * BASE_SLICE.as_nanos());
    }
}

#[test]
fn slice_boundary_and_overrun_charge_all_execution_without_wrapping() {
    for elapsed in [BASE_SLICE, BASE_SLICE * 4, Duration::MAX] {
        let mut task = active(normal());
        task.account(elapsed, normal(), ScheduleReason::Preempt);
        assert_eq!(task.runtime().get(), elapsed.as_nanos());
        assert_eq!(task.remaining(), BASE_SLICE);
        assert_eq!(
            task.deadline().get(),
            elapsed.as_nanos() + BASE_SLICE.as_nanos()
        );
    }
}

#[test]
fn blocking_charges_execution_before_deactivation_and_wakeup_clamps() {
    let mut task = active(normal());
    task.account(Duration::from_millis(2), normal(), ScheduleReason::Block);
    task.deactivate();
    assert_eq!(task.runtime().get(), 2_000_000);
    assert!(task.remaining().is_zero());
    task.activate(VirtualTime::new(5_000_000), normal());
    assert_eq!(task.runtime().get(), 5_000_000);
    assert_eq!(task.remaining(), BASE_SLICE);
    task.activate(VirtualTime::ZERO, normal());
    assert_eq!(task.runtime().get(), 5_000_000);
}

#[test]
fn fractional_runtime_survives_many_short_observations() {
    for priority in 0..40 {
        let weight = Weight::for_priority(priority).unwrap();
        let mut whole = active(weight);
        let mut split = whole;
        whole.account(Duration::from_nanos(12_345), weight, ScheduleReason::Wake);
        for _ in 0..12_345 {
            split.account(Duration::from_nanos(1), weight, ScheduleReason::Wake);
        }
        assert_eq!(split.runtime(), whole.runtime());
        assert_eq!(split.remaining(), whole.remaining());
        assert_eq!(split.deadline(), whole.deadline());
    }
}

#[test]
fn reweighting_discards_only_the_old_fraction() {
    let high = Weight::for_priority(0).unwrap();
    let mut task = active(high);
    task.account(Duration::from_nanos(1), high, ScheduleReason::Preempt);
    assert_eq!(task.runtime(), VirtualTime::ZERO);
    task.account(Duration::from_nanos(1), normal(), ScheduleReason::Preempt);
    assert_eq!(task.runtime(), VirtualTime::new(1));
}

#[test]
fn cpu_clock_uses_preceding_population_and_never_charges_idle() {
    let mut clock = running_clock(2 * normal().get());
    clock.settle(2_000_000);
    assert_eq!(clock.time(), VirtualTime::new(1_000_000));
    clock.set_activity(2_000_000, CpuActivity::Idle);
    clock.set_weight(2_000_000, normal().get());
    clock.settle(100_000_000_000);
    assert_eq!(clock.time(), VirtualTime::new(1_000_000));
    clock.advance_to(100_000_000_000, VirtualTime::new(4_000_000));
    clock.advance_to(100_000_000_000, VirtualTime::ZERO);
    assert_eq!(clock.time(), VirtualTime::new(4_000_000));
}

#[test]
fn cpu_clock_partitioning_preserves_fractional_progress() {
    let mut whole = running_clock(88_761);
    let mut split = whole;
    whole.settle(100_000);
    for now in 1..=100_000 {
        split.settle(now);
    }
    assert_eq!(split.time(), whole.time());
}

#[test]
fn migration_preserves_positive_and_negative_lag_and_real_slice() {
    for (source, destination, expected) in [(10, 20, 25), (20, 30, 25), (30, 10, 0)] {
        let mut task = active(normal());
        task.account(Duration::from_nanos(15), normal(), ScheduleReason::Preempt);
        let remaining = task.remaining();
        task.migrate(
            VirtualTime::new(source),
            VirtualTime::new(destination),
            normal(),
        );
        assert_eq!(task.runtime(), VirtualTime::new(expected));
        assert_eq!(task.remaining(), remaining);
        assert_eq!(task.deadline().get(), expected + remaining.as_nanos());
    }
}

#[test]
fn wide_virtual_time_does_not_truncate_during_migration_or_overflow() {
    let mut task = active(normal());
    let high = VirtualTime::new(u128::from(u64::MAX) * 4);
    task.migrate(VirtualTime::ZERO, high, normal());
    assert_eq!(task.runtime(), high);
    task.migrate(VirtualTime::ZERO, VirtualTime::MAX, normal());
    task.account(Duration::MAX, normal(), ScheduleReason::Yield);
    assert_eq!(task.runtime(), VirtualTime::MAX);
    assert_eq!(task.deadline(), VirtualTime::MAX);
    let mut clock = running_clock(1);
    clock.advance_to(0, VirtualTime::MAX);
    clock.settle(u128::MAX);
    assert_eq!(clock.time(), VirtualTime::MAX);
}

#[test]
fn remote_steal_settles_the_old_population_without_resetting_owner_execution() {
    use std::sync::{Arc, Mutex};

    for (before, after, expected) in [(2048, 1024, 9_000_000), (3072, 2048, 5_000_000)] {
        let clock = Arc::new(Mutex::new(running_clock(before)));
        let remote = Arc::clone(&clock);
        std::thread::spawn(move || remote.lock().unwrap().set_weight(6_000_000, after))
            .join()
            .unwrap();

        let mut clock = clock.lock().unwrap();
        // A local scheduler may have sampled its owner's time before waiting
        // for the lock. That older sample must not rewind the remote boundary.
        clock.settle(5_000_000);
        clock.settle(12_000_000);
        assert_eq!(clock.time(), VirtualTime::new(expected));
        assert_eq!(clock.total_weight(), after);

        let mut owner = active(normal());
        owner.account(Duration::from_millis(12), normal(), ScheduleReason::Preempt);
        assert_eq!(owner.runtime(), VirtualTime::new(12_000_000));
        assert_eq!(owner.remaining(), BASE_SLICE - Duration::from_millis(12));
    }
}

#[test]
fn migration_uses_both_clocks_at_the_population_change_timestamp() {
    let mut source = running_clock(3 * normal().get());
    let mut destination = running_clock(normal().get());
    let mut task = active(normal());
    task.account(Duration::from_millis(3), normal(), ScheduleReason::Preempt);
    let remaining = task.remaining();

    source.set_weight(6_000_000, 2 * normal().get());
    destination.set_weight(6_000_000, 2 * normal().get());
    task.migrate(source.time(), destination.time(), normal());
    assert_eq!(source.time(), VirtualTime::new(2_000_000));
    assert_eq!(destination.time(), VirtualTime::new(6_000_000));
    assert_eq!(task.runtime(), VirtualTime::new(7_000_000));
    assert_eq!(task.remaining(), remaining);

    source.settle(12_000_000);
    destination.settle(12_000_000);
    assert_eq!(source.time(), VirtualTime::new(5_000_000));
    assert_eq!(destination.time(), VirtualTime::new(9_000_000));
}

#[test]
fn idle_population_changes_and_zero_weight_never_charge_idle_service() {
    let mut clock = FairClock::new();
    clock.set_weight(0, normal().get());
    clock.set_weight(10_000_000, 0);
    clock.set_activity(20_000_000, CpuActivity::Running);
    clock.settle(30_000_000);
    assert_eq!(clock.time(), VirtualTime::ZERO);
    clock.set_weight(30_000_000, normal().get());
    clock.settle(35_000_000);
    assert_eq!(clock.time(), VirtualTime::new(5_000_000));
    clock.set_activity(35_000_000, CpuActivity::Idle);
    clock.settle(100_000_000);
    assert_eq!(clock.time(), VirtualTime::new(5_000_000));
}

#[test]
fn full_width_clock_intervals_divide_before_saturating() {
    let mut normal_clock = running_clock(normal().get());
    normal_clock.settle(u128::MAX);
    assert_eq!(normal_clock.time(), VirtualTime::MAX);
    normal_clock.settle(0);
    assert_eq!(normal_clock.time(), VirtualTime::MAX);

    let mut high_weight = running_clock(2048);
    high_weight.settle(u128::MAX);
    assert_eq!(high_weight.time(), VirtualTime::new(u128::MAX / 2));
    let mut low_weight = running_clock(1);
    low_weight.settle(u128::MAX);
    assert_eq!(low_weight.time(), VirtualTime::MAX);
}

#[test]
fn borrowed_scheme_service_is_charged_to_the_same_owner() {
    let mut direct = active(normal());
    let mut borrowed = direct;
    direct.account(Duration::from_millis(5), normal(), ScheduleReason::Preempt);
    // No accounting reset occurs on physical direct switches. The scheduler
    // charges the owner's whole interval when it next reconsiders the owner.
    borrowed.account(Duration::from_millis(5), normal(), ScheduleReason::Block);
    assert_eq!(direct.runtime(), borrowed.runtime());
    assert_eq!(direct.remaining(), borrowed.remaining());
}

#[test]
fn competing_tasks_receive_weighted_service_with_irregular_events() {
    // This independent selection model checks the accounting primitive. It
    // does not exercise kernel run queues, physical handoffs or migration.
    let weights = [
        normal(),
        Weight::for_priority(25).unwrap(),
        Weight::for_priority(15).unwrap(),
    ];
    let mut tasks = weights.map(active);
    let mut service = [0u128; 3];
    let total_weight = weights.iter().map(|weight| weight.get()).sum();
    let mut clock = running_clock(total_weight);
    let mut now = 0;
    for event in 0..20_000u64 {
        let eligible = tasks.iter().any(|task| task.runtime() <= clock.time());
        if !eligible {
            clock.advance_to(now, tasks.iter().map(FairState::runtime).min().unwrap());
        }
        let next = (0..tasks.len())
            .filter(|&i| tasks[i].runtime() <= clock.time())
            .min_by_key(|&i| {
                (
                    tasks[i].deadline(),
                    core::cmp::Reverse(tasks[i].remaining()),
                    i,
                )
            })
            .unwrap();
        let elapsed = Duration::from_nanos(100_000 + event * 7919 % 1_000_000);
        service[next] += elapsed.as_nanos();
        now += elapsed.as_nanos();
        clock.settle(now);
        tasks[next].account(elapsed, weights[next], ScheduleReason::Preempt);
    }
    let total: u128 = service.iter().sum();
    for i in 0..tasks.len() {
        let expected = total * u128::from(weights[i].get()) / u128::from(total_weight);
        // At most a few outstanding slices at this finite sample boundary.
        assert!(
            service[i].abs_diff(expected) < BASE_SLICE.as_nanos() * 4,
            "service {:?} at {:?}",
            service,
            weights
        );
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct Cpu(u32);

impl CpuId for Cpu {
    fn index(self) -> usize {
        self.0 as usize
    }

    fn from_index(index: usize) -> Self {
        Self(index as u32)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum CpuMode {
    Running,
    Idle,
    Blocked,
}

struct FakeCpu {
    mode: CpuMode,
    remote: Vec<u32>,
    local: Vec<u32>,
    run_queue: Vec<u32>,
    ipis: usize,
}

struct FakeScheduler {
    cpus: Vec<FakeCpu>,
}

impl FakeScheduler {
    fn new(count: usize) -> Self {
        Self {
            cpus: (0..count)
                .map(|_| FakeCpu {
                    mode: CpuMode::Running,
                    remote: Vec::new(),
                    local: Vec::new(),
                    run_queue: Vec::new(),
                    ipis: 0,
                })
                .collect(),
        }
    }

    fn online(&self, cpu: Cpu) -> bool {
        (cpu.0 as usize) < self.cpus.len()
    }

    fn route(&self, current: Cpu, target: Option<Cpu>) -> WakeupRoute<Cpu> {
        wakeup_route(current, target, |cpu| self.online(cpu))
    }

    /// `context::wakeup_context`: queue locally, or on the target CPU with one IPI.
    fn wake(&mut self, current: Cpu, target: Option<Cpu>, context: u32) {
        match self.route(current, target) {
            WakeupRoute::Local => self.cpus[current.0 as usize].local.push(context),
            WakeupRoute::Remote { cpu } => {
                self.cpus[cpu.0 as usize].remote.push(context);
                self.send_ipi(cpu);
            }
        }
    }

    fn enqueue_remote_without_ipi(
        &mut self,
        current: Cpu,
        target: Cpu,
        context: u32,
    ) -> WakeupRoute<Cpu> {
        let route = self.route(current, Some(target));
        if let WakeupRoute::Remote { cpu } = route {
            self.cpus[cpu.0 as usize].remote.push(context);
        }
        route
    }

    fn send_ipi(&mut self, cpu: Cpu) {
        self.cpus[cpu.0 as usize].ipis += 1;
    }

    /// The wake-up part of `schedule`: drain cross-CPU wake-ups, then run the local ones.
    fn schedule(&mut self, cpu: Cpu) {
        let state = &mut self.cpus[cpu.0 as usize];
        let FakeCpu {
            mode,
            remote,
            local,
            run_queue,
            ..
        } = state;
        drain_remote(remote.drain(..), local);
        run_queue.append(local);
        *mode = CpuMode::Running;
    }
}

#[derive(Debug, Eq, PartialEq)]
enum ForwardEvent {
    Enqueue(Cpu, u32),
    Ipi(Cpu),
}

#[test]
fn a_targeted_wakeup_routes_to_the_target_cpu_not_the_waker() {
    let mut system = FakeScheduler::new(3);
    system.cpus[1].mode = CpuMode::Idle;

    system.wake(Cpu(0), Some(Cpu(1)), 42);

    // The waker CPU 0 has nothing queued.
    assert!(system.cpus[0].local.is_empty());
    assert!(system.cpus[0].remote.is_empty());
    assert!(system.cpus[0].run_queue.is_empty());
    assert_eq!(system.cpus[0].ipis, 0);

    // Target CPU 1 owns the wake-up and gets the only IPI.
    assert_eq!(system.cpus[1].remote, vec![42]);
    assert!(system.cpus[1].local.is_empty());
    assert!(system.cpus[1].run_queue.is_empty());
    assert_eq!(system.cpus[1].ipis, 1);
    assert!(system.cpus[2].remote.is_empty());
    assert!(system.cpus[2].local.is_empty());
    assert_eq!(system.cpus[2].ipis, 0);

    system.schedule(Cpu(0));
    assert!(system.cpus[0].run_queue.is_empty());
    assert_eq!(
        system.cpus[1].remote,
        vec![42],
        "CPU 0 must not drain CPU 1's list"
    );

    system.schedule(Cpu(1));
    assert!(system.cpus[1].remote.is_empty());
    assert!(system.cpus[1].local.is_empty());
    assert_eq!(system.cpus[1].run_queue, vec![42]);
}

#[test]
fn missing_current_and_offline_targets_stay_on_the_waking_cpu() {
    for target in [None, Some(Cpu(0)), Some(Cpu(3))] {
        let mut system = FakeScheduler::new(2);
        assert_eq!(system.route(Cpu(0), target), WakeupRoute::Local);

        system.wake(Cpu(0), target, 7);

        assert_eq!(system.cpus[0].local, vec![7]);
        assert!(system.cpus[0].remote.is_empty());
        assert_eq!(system.cpus[0].ipis, 0);
        assert!(system.cpus[1].local.is_empty());
        assert!(system.cpus[1].remote.is_empty());
        assert_eq!(system.cpus[1].ipis, 0);
    }
}

#[test]
fn a_wakeup_with_a_suppressed_ipi_drains_at_the_next_idle_or_blocked_schedule() {
    for mode in [CpuMode::Idle, CpuMode::Blocked] {
        let mut system = FakeScheduler::new(2);
        system.cpus[1].mode = mode;
        system.cpus[1].local.push(5);
        let route = system.enqueue_remote_without_ipi(Cpu(0), Cpu(1), 99);

        assert_eq!(route, WakeupRoute::Remote { cpu: Cpu(1) });
        assert_eq!(system.cpus[1].ipis, 0);
        assert_eq!(system.cpus[1].remote, vec![99]);
        assert!(system.cpus[1].run_queue.is_empty());
        assert!(system.cpus[0].local.is_empty());
        assert!(system.cpus[0].remote.is_empty());

        system.schedule(Cpu(1));

        assert!(system.cpus[1].remote.is_empty());
        assert!(system.cpus[1].local.is_empty());
        assert_eq!(system.cpus[1].run_queue, vec![5, 99]);
        assert_eq!(system.cpus[1].mode, CpuMode::Running);
    }
}

#[test]
fn drain_moves_remote_wakeups_after_existing_local_ones_and_reports_count() {
    let mut remote = vec![1, 2, 3];
    let mut local = vec![9];
    assert_eq!(drain_remote(remote.drain(..), &mut local), 3);
    assert!(remote.is_empty());
    assert_eq!(local, vec![9, 1, 2, 3]);
    assert_eq!(drain_remote(remote.drain(..), &mut local), 0);
    assert_eq!(local, vec![9, 1, 2, 3]);
}

#[test]
fn forwarded_contexts_enqueue_all_then_send_one_ipi_per_target() {
    let offline = Cpu(9);
    let forward = [
        (Cpu(2), 10_u32),
        (Cpu(1), 11),
        (offline, 12),
        (Cpu(2), 13),
        (Cpu(1), 14),
    ];
    let events = RefCell::new(Vec::new());

    let ipis = forward_wakeups::<_, _, 1>(
        forward,
        |target, context| {
            if target == offline {
                return false;
            }
            events
                .borrow_mut()
                .push(ForwardEvent::Enqueue(target, context));
            true
        },
        |target| {
            events.borrow_mut().push(ForwardEvent::Ipi(target));
        },
    );

    assert_eq!(ipis, 2);
    assert_eq!(
        events.into_inner(),
        vec![
            ForwardEvent::Enqueue(Cpu(2), 10),
            ForwardEvent::Enqueue(Cpu(1), 11),
            ForwardEvent::Enqueue(Cpu(2), 13),
            ForwardEvent::Enqueue(Cpu(1), 14),
            ForwardEvent::Ipi(Cpu(1)),
            ForwardEvent::Ipi(Cpu(2)),
        ]
    );
}

#[cfg(feature = "alloc")]
#[test]
fn live_reweight_changes_queued_entity_in_both_directions() {
    let normal = normal();
    let high = Weight::for_priority(10).unwrap();
    let low = Weight::for_priority(25).unwrap();
    let id = EntityId::new(1);

    let mut entity = FairEntity::new(normal);
    entity.activate(VirtualTime::ZERO);
    entity.account(Duration::from_millis(4), ScheduleReason::Preempt);
    let runtime = entity.runtime();
    let remaining = entity.remaining();
    let initial_deadline = entity.deadline();
    assert_eq!(initial_deadline, deadline_for(runtime, remaining, normal));

    let mut queue = FairRunQueue::new();
    queue.enqueue(id, entity, 0).unwrap();
    assert_eq!(queue.clock().total_weight(), normal.get());

    assert_eq!(
        queue.reweight(id, high, 0).unwrap(),
        ReweightOutcome::Changed
    );
    let increased = *queue.entity(id).unwrap();
    assert_eq!(increased.weight(), high);
    assert_eq!(increased.runtime(), runtime);
    assert_eq!(increased.remaining(), remaining);
    assert_eq!(increased.deadline(), deadline_for(runtime, remaining, high));
    assert!(increased.deadline() < initial_deadline);
    assert_eq!(queue.clock().total_weight(), high.get());

    assert_eq!(
        queue.reweight(id, low, 0).unwrap(),
        ReweightOutcome::Changed
    );
    let decreased = queue.entity(id).unwrap();
    assert_eq!(decreased.weight(), low);
    assert_eq!(decreased.runtime(), runtime);
    assert_eq!(decreased.remaining(), remaining);
    assert_eq!(decreased.deadline(), deadline_for(runtime, remaining, low));
    assert!(decreased.deadline() > initial_deadline);
    assert_eq!(queue.clock().total_weight(), low.get());
}

#[cfg(feature = "alloc")]
#[test]
fn live_reweight_preserves_numeric_virtual_lag() {
    let normal = normal();
    let high = Weight::for_priority(5).unwrap();
    let id = EntityId::new(7);

    let mut entity = FairEntity::new(normal);
    entity.activate(VirtualTime::ZERO);
    entity.account(Duration::from_millis(5), ScheduleReason::Preempt);

    let mut queue = FairRunQueue::new();
    queue.enqueue(id, entity, 0).unwrap();
    queue.set_activity(0, CpuActivity::Running);
    queue.settle(12_000_000);
    assert_eq!(queue.clock().time(), VirtualTime::new(12_000_000));

    let before = queue.entity(id).unwrap().lag(queue.clock().time());
    assert_eq!(before.get(), -7_000_000);
    let runtime = queue.entity(id).unwrap().runtime();
    let remaining = queue.entity(id).unwrap().remaining();

    assert_eq!(
        queue.reweight(id, high, 12_000_000).unwrap(),
        ReweightOutcome::Changed
    );
    let after = queue.entity(id).unwrap().lag(queue.clock().time());
    assert_eq!(after, before);
    assert_eq!(after.get(), -7_000_000);
    assert_eq!(queue.entity(id).unwrap().runtime(), runtime);
    assert_eq!(queue.entity(id).unwrap().remaining(), remaining);
    assert_eq!(queue.clock().time(), VirtualTime::new(12_000_000));
}

#[cfg(feature = "alloc")]
#[test]
fn live_reweight_recomputes_deadline_and_restores_queue_order() {
    let mid = normal();
    let faster = Weight::for_priority(15).unwrap();
    let low = Weight::for_priority(25).unwrap();
    let high = Weight::for_priority(5).unwrap();
    let slower = Weight::for_priority(30).unwrap();
    let a = EntityId::new(1);
    let b = EntityId::new(2);
    let c = EntityId::new(3);

    let entity = |weight| {
        let mut entity = FairEntity::new(weight);
        entity.activate(VirtualTime::ZERO);
        entity
    };
    let mut queue = FairRunQueue::new();
    queue.enqueue(a, entity(mid), 0).unwrap();
    queue.enqueue(b, entity(faster), 0).unwrap();
    queue.enqueue(c, entity(low), 0).unwrap();
    assert_eq!(queue.queued().collect::<Vec<_>>(), vec![b, a, c]);
    assert_eq!(
        queue.entity(a).unwrap().deadline(),
        deadline_for(VirtualTime::ZERO, BASE_SLICE, mid)
    );

    assert_eq!(
        queue.reweight(a, high, 0).unwrap(),
        ReweightOutcome::Changed
    );
    assert_eq!(
        queue.entity(a).unwrap().deadline(),
        deadline_for(VirtualTime::ZERO, BASE_SLICE, high)
    );
    assert!(queue.entity(a).unwrap().deadline() < queue.entity(b).unwrap().deadline());
    assert_eq!(queue.queued().collect::<Vec<_>>(), vec![a, b, c]);
    assert_eq!(
        queue.clock().total_weight(),
        high.get() + faster.get() + low.get()
    );

    assert_eq!(
        queue.reweight(a, slower, 0).unwrap(),
        ReweightOutcome::Changed
    );
    assert_eq!(
        queue.entity(a).unwrap().deadline(),
        deadline_for(VirtualTime::ZERO, BASE_SLICE, slower)
    );
    assert!(queue.entity(a).unwrap().deadline() > queue.entity(c).unwrap().deadline());
    assert_eq!(queue.queued().collect::<Vec<_>>(), vec![b, c, a]);
    assert_eq!(
        queue.clock().total_weight(),
        slower.get() + faster.get() + low.get()
    );
}

#[cfg(feature = "alloc")]
#[test]
fn live_reweight_updates_running_entity_without_reordering_queue() {
    let normal = normal();
    let high = Weight::for_priority(5).unwrap();
    let running_id = EntityId::new(10);
    let queued_id = EntityId::new(11);

    let mut running = FairEntity::new(normal);
    running.activate(VirtualTime::ZERO);
    running.account(Duration::from_millis(3), ScheduleReason::Preempt);
    let runtime = running.runtime();
    let remaining = running.remaining();

    let mut waiting = FairEntity::new(normal);
    waiting.activate(VirtualTime::ZERO);

    let mut queue = FairRunQueue::new();
    queue.enqueue(queued_id, waiting, 0).unwrap();
    queue.enqueue(running_id, running, 0).unwrap();
    queue.set_running(running_id).unwrap();
    assert_eq!(queue.running(), Some(running_id));
    assert_eq!(queue.queued().collect::<Vec<_>>(), vec![queued_id]);

    queue.set_activity(0, CpuActivity::Running);
    queue.settle(5_000_000);
    assert_eq!(queue.clock().time(), VirtualTime::new(2_500_000));
    let lag_before = queue.entity(running_id).unwrap().lag(queue.clock().time());

    assert_eq!(
        queue.reweight(running_id, high, 5_000_000).unwrap(),
        ReweightOutcome::Changed
    );
    let entity = queue.entity(running_id).unwrap();
    assert_eq!(entity.weight(), high);
    assert_eq!(entity.runtime(), runtime);
    assert_eq!(entity.remaining(), remaining);
    assert_eq!(entity.deadline(), deadline_for(runtime, remaining, high));
    assert_eq!(entity.lag(queue.clock().time()), lag_before);
    assert_eq!(queue.running(), Some(running_id));
    assert_eq!(queue.queued().collect::<Vec<_>>(), vec![queued_id]);
    assert_eq!(queue.clock().total_weight(), high.get() + normal.get());
}

#[cfg(feature = "alloc")]
#[test]
fn live_reweight_to_same_weight_is_a_no_op() {
    let normal = normal();
    let id = EntityId::new(20);
    let mut entity = FairEntity::new(normal);
    entity.activate(VirtualTime::ZERO);
    entity.account(Duration::from_millis(2), ScheduleReason::Preempt);

    let mut queue = FairRunQueue::new();
    queue.enqueue(id, entity, 0).unwrap();
    queue.set_activity(0, CpuActivity::Running);
    queue.settle(5_000_000);
    let time = queue.clock().time();
    let deadline = queue.entity(id).unwrap().deadline();
    let lag = queue.entity(id).unwrap().lag(time);
    let order = queue.queued().collect::<Vec<_>>();

    // A later timestamp would advance the clock if the reweight were not a no-op.
    assert_eq!(
        queue.reweight(id, normal, 50_000_000).unwrap(),
        ReweightOutcome::Unchanged
    );
    assert_eq!(queue.clock().time(), time);
    assert_eq!(queue.entity(id).unwrap().weight(), normal);
    assert_eq!(queue.entity(id).unwrap().deadline(), deadline);
    assert_eq!(queue.entity(id).unwrap().lag(queue.clock().time()), lag);
    assert_eq!(queue.queued().collect::<Vec<_>>(), order);
    assert_eq!(queue.clock().total_weight(), normal.get());
}

#[cfg(feature = "alloc")]
#[test]
fn live_reweight_of_unknown_or_removed_entity_returns_typed_error() {
    let normal = normal();
    let high = Weight::for_priority(10).unwrap();
    let mut queue = FairRunQueue::new();

    let unknown = EntityId::new(99);
    assert_eq!(
        queue.reweight(unknown, high, 0),
        Err(RunQueueError::UnknownEntity(unknown))
    );

    let id = EntityId::new(42);
    let mut entity = FairEntity::new(normal);
    entity.activate(VirtualTime::ZERO);
    queue.enqueue(id, entity, 0).unwrap();
    assert_eq!(queue.remove(id, 0).unwrap().weight(), normal);
    assert_eq!(queue.clock().total_weight(), 0);
    assert!(queue.entity(id).is_none());
    assert_eq!(
        queue.reweight(id, high, 0),
        Err(RunQueueError::UnknownEntity(id))
    );
    assert!(queue.remove(id, 0).is_none());
}

#[cfg(feature = "alloc")]
#[test]
fn live_reweight_settles_the_preceding_interval_at_the_old_weight() {
    let normal = normal();
    let high = Weight::for_priority(5).unwrap();
    let id = EntityId::new(33);
    let mut entity = FairEntity::new(normal);
    entity.activate(VirtualTime::ZERO);

    let mut queue = FairRunQueue::new();
    queue.enqueue(id, entity, 0).unwrap();
    queue.set_activity(0, CpuActivity::Running);

    assert_eq!(
        queue.reweight(id, high, 10_000_000).unwrap(),
        ReweightOutcome::Changed
    );
    assert_eq!(queue.clock().time(), VirtualTime::new(10_000_000));
    assert_eq!(queue.clock().total_weight(), high.get());
}

#[cfg(feature = "alloc")]
#[test]
fn delayed_live_reweight_charges_old_weight_through_the_queued_write() {
    let normal = normal();
    let high = Weight::for_priority(5).unwrap();
    let id = EntityId::new(44);
    let mut entity = FairEntity::new(normal);
    entity.activate(VirtualTime::ZERO);

    let mut queue = FairRunQueue::new();
    queue.enqueue(id, entity, 0).unwrap();
    queue.set_activity(0, CpuActivity::Running);
    // A scheduler observation settles at 110 us while the old weight is active.
    queue.settle(110_000);
    assert_eq!(queue.clock().time(), VirtualTime::new(110_000));
    assert_eq!(queue.clock().total_weight(), normal.get());

    // The write samples time inside the locked queue, after that observation.
    assert_eq!(
        queue.reweight(id, high, 130_000).unwrap(),
        ReweightOutcome::Changed
    );
    assert_eq!(queue.clock().time(), VirtualTime::new(130_000));
    assert_eq!(queue.clock().total_weight(), high.get());

    // Only time after the write is charged at the new aggregate weight.
    queue.settle(140_000);
    assert_eq!(
        queue.clock().time(),
        VirtualTime::new(130_000 + 10_000 * NORMAL_WEIGHT / u128::from(high.get()))
    );
}

#[test]
fn reweight_between_observations_keeps_past_service_at_the_old_weight() {
    let normal = normal();
    let high = Weight::for_priority(10).unwrap();
    let mut task = active(normal);

    task.account(Duration::from_millis(8), normal, ScheduleReason::Reconsider);
    task.reweight(high);
    assert_eq!(task.runtime(), VirtualTime::new(8_000_000));
    assert_eq!(
        task.deadline(),
        VirtualTime::new(
            8_000_000 + task.remaining().as_nanos() * NORMAL_WEIGHT / u128::from(high.get())
        )
    );

    task.account(Duration::from_millis(4), high, ScheduleReason::Preempt);
    assert_eq!(
        task.runtime(),
        VirtualTime::new(8_000_000 + 4_000_000 * NORMAL_WEIGHT / u128::from(high.get()))
    );
}
