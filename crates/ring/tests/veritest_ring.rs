use std::collections::VecDeque;
use std::sync::atomic::AtomicU64;

use ferric_ring::queue::PushError;
use ferric_ring::{Consumer, Cqe, Layout, Producer};
use veritest::model_check;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum RingOp {
    Push,
    Pop,
    PushWhenFull,
}

#[model_check(max_states = 4_000, max_depth = 7, seed = 0xfe03_0001)]
fn spsc_ring_fifo_and_full_empty_invariants() {
    init! {
        Vec::<RingOp>::new()
    }

    actions! {
        RingOp::Push,
        RingOp::Pop,
        RingOp::PushWhenFull,
    }

    step! {
        |ops: &Vec<RingOp>, op: &RingOp| {
            if ops.len() >= 6 {
                return None;
            }
            let mut next = ops.clone();
            next.push(*op);
            Some(next)
        }
    }

    invariant! {
        |ops: &Vec<RingOp>| {
            let layout = Layout::new(4, 4).expect("powers of two");
            let mem: Vec<AtomicU64> = (0..layout.words()).map(|_| AtomicU64::new(0)).collect();
            let mem = &mem[..];
            let mut producer = Producer::<Cqe>::new(layout.cq());
            let mut consumer = Consumer::<Cqe>::new(layout.cq());
            let mut model: VecDeque<Cqe> = VecDeque::new();
            let mut next_id = 1u64;

            for op in ops {
                match op {
                    RingOp::Push => {
                        let cqe = Cqe::new(next_id, next_id as i64);
                        next_id += 1;
                        match producer.push(mem, &cqe) {
                            Ok(()) => {
                                if model.len() >= 4 {
                                    return false;
                                }
                                model.push_back(cqe);
                            }
                            Err(PushError::Full) => {
                                if model.len() != 4 {
                                    return false;
                                }
                            }
                            Err(_) => return false,
                        }
                    }
                    RingOp::PushWhenFull => {
                        while model.len() < 4 {
                            let cqe = Cqe::new(next_id, next_id as i64);
                            next_id += 1;
                            if producer.push(mem, &cqe).is_err() {
                                return false;
                            }
                            model.push_back(cqe);
                        }
                        let overflow = Cqe::new(next_id, -1);
                        if producer.push(mem, &overflow) != Err(PushError::Full) {
                            return false;
                        }
                    }
                    RingOp::Pop => match consumer.pop(mem) {
                        Ok(Some(cqe)) => {
                            if model.pop_front() != Some(cqe) {
                                return false;
                            }
                        }
                        Ok(None) => {
                            if !model.is_empty() {
                                return false;
                            }
                        }
                        Err(_) => return false,
                    },
                }
            }
            true
        }
    }
}
