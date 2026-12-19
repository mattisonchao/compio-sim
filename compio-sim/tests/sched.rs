//! Tests of task ordering.

use std::{cell::RefCell, collections::BTreeSet, future::poll_fn, rc::Rc, task::Poll};

use compio_sim::{Builder, Scheduling, Trace};

/// Lets every other runnable task run before this one runs again.
async fn yield_now() {
    let mut yielded = false;
    poll_fn(|cx| {
        if yielded {
            Poll::Ready(())
        } else {
            yielded = true;
            cx.waker().wake_by_ref();
            Poll::Pending
        }
    })
    .await
}

/// Runs four tasks that each take three steps, and returns the order of the
/// steps and the trace.
fn interleaving(seed: u64, scheduling: Scheduling) -> (Vec<(u32, u32)>, Trace) {
    let mut sim = Builder::new()
        .seed(seed)
        .scheduling(scheduling)
        .build()
        .unwrap();
    let order = sim
        .block_on(async {
            let order = Rc::new(RefCell::new(Vec::new()));
            let tasks: Vec<_> = (0..4)
                .map(|task| {
                    let order = order.clone();
                    compio::runtime::spawn(async move {
                        for step in 0..3 {
                            order.borrow_mut().push((task, step));
                            yield_now().await;
                        }
                    })
                })
                .collect();
            for task in tasks {
                task.await.unwrap();
            }
            order.take()
        })
        .unwrap();
    (order, sim.trace())
}

#[test]
fn random_order_replays_from_the_seed() {
    for seed in 0..16 {
        let (order, trace) = interleaving(seed, Scheduling::Random);
        let (again, trace_again) = interleaving(seed, Scheduling::Random);
        assert_eq!(order, again, "seed {seed}");
        assert_eq!(trace.first_divergence(&trace_again), None, "seed {seed}");
        assert!(!trace.is_empty(), "the choices are recorded");
    }
}

#[test]
fn random_order_differs_between_seeds() {
    let orders: BTreeSet<_> = (0..16)
        .map(|seed| interleaving(seed, Scheduling::Random).0)
        .collect();
    assert!(orders.len() > 8, "only {} interleavings", orders.len());
    // Every task still takes its steps in order.
    for order in orders {
        for task in 0..4 {
            let steps: Vec<_> = order.iter().filter(|s| s.0 == task).map(|s| s.1).collect();
            assert_eq!(steps, [0, 1, 2]);
        }
    }
}

#[test]
fn fifo_order_is_the_same_for_every_seed() {
    let round_robin: Vec<_> = (0..3)
        .flat_map(|step| (0..4).map(move |task| (task, step)))
        .collect();
    for seed in 0..4 {
        let (order, trace) = interleaving(seed, Scheduling::Fifo);
        assert_eq!(order, round_robin);
        assert!(trace.is_empty(), "FIFO draws nothing");
    }
}
