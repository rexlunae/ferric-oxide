use std::collections::{BTreeSet, VecDeque};

use ferric_blkqueue::command_ids::CommandIds;
use ferric_blkqueue::{QueuePolicy, Route};
use veritest::{model_check, property};

#[property(cases = 256, seed = 0xfe02_0001)]
fn queue_policy_routing_and_raw_roundtrip(raw: u64, in_flight: usize) {
    match QueuePolicy::from_raw(raw) {
        Some(policy) => {
            assert!(raw <= 2);
            assert_eq!(policy as u64, raw);
            match policy {
                QueuePolicy::Adaptive => {
                    let expected = if in_flight == 0 {
                        Route::Main
                    } else {
                        Route::Worker
                    };
                    assert_eq!(policy.route(in_flight), expected);
                }
                QueuePolicy::MainQueue => assert_eq!(policy.route(in_flight), Route::Main),
                QueuePolicy::Workers => assert_eq!(policy.route(in_flight), Route::Worker),
                _ => unreachable!("all known variants handled"),
            }
        }
        None => assert!(raw > 2),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum PoolOp {
    Allocate,
    ReleaseOldest,
    ReleaseNewest,
    ReleaseDuplicate,
    ReleaseUnused,
}

#[model_check(max_states = 4_500, max_depth = 6, seed = 0xfe02_0002)]
fn command_ids_pool_state_machine() {
    init! {
        Vec::<PoolOp>::new()
    }

    actions! {
        PoolOp::Allocate,
        PoolOp::ReleaseOldest,
        PoolOp::ReleaseNewest,
        PoolOp::ReleaseDuplicate,
        PoolOp::ReleaseUnused,
    }

    step! {
        |ops: &Vec<PoolOp>, op: &PoolOp| {
            if ops.len() >= 5 {
                return None;
            }
            let mut next = ops.clone();
            next.push(*op);
            Some(next)
        }
    }

    invariant! {
        |ops: &Vec<PoolOp>| {
            let mut pool = CommandIds::new();
            let mut live_order: VecDeque<u16> = VecDeque::new();
            let mut live_set: BTreeSet<u16> = BTreeSet::new();
            let mut last_released: Option<u16> = None;

            for op in ops {
                match op {
                    PoolOp::Allocate => {
                        let Some(id) = pool.allocate() else {
                            return false;
                        };
                        if !live_set.insert(id) {
                            return false;
                        }
                        live_order.push_back(id);
                    }
                    PoolOp::ReleaseOldest => {
                        if let Some(id) = live_order.pop_front() {
                            if !pool.release(id) || !live_set.remove(&id) {
                                return false;
                            }
                            last_released = Some(id);
                        }
                    }
                    PoolOp::ReleaseNewest => {
                        if let Some(id) = live_order.pop_back() {
                            if !pool.release(id) || !live_set.remove(&id) {
                                return false;
                            }
                            last_released = Some(id);
                        }
                    }
                    PoolOp::ReleaseDuplicate => {
                        if let Some(id) = last_released
                            && !live_set.contains(&id)
                            && pool.release(id)
                        {
                            return false;
                        }
                    }
                    PoolOp::ReleaseUnused => {
                        if !live_set.contains(&65_000) && pool.release(65_000) {
                            return false;
                        }
                    }
                }
            }

            // Draining every live identifier must succeed cleanly once.
            for id in live_order {
                if !pool.release(id) {
                    return false;
                }
                if pool.release(id) {
                    return false;
                }
            }
            true
        }
    }
}
