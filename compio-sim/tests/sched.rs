//! Tests of task ordering.

use std::cell::RefCell;
use std::collections::BTreeSet;
use std::future::poll_fn;
use std::rc::Rc;
use std::task::Poll;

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

#[test]
fn pct_depth_one_runs_each_task_to_completion() {
    let mut first_tasks = BTreeSet::new();
    for seed in 0..16 {
        let (order, _) = interleaving(
            seed,
            Scheduling::Pct {
                depth: 1,
                steps: 100,
            },
        );
        // A task that only yields keeps the highest priority, so the tasks
        // run one after another, in an order drawn from the seed.
        for chunk in order.chunks(3) {
            assert!(
                chunk.iter().all(|s| s.0 == chunk[0].0),
                "seed {seed}: {order:?}"
            );
        }
        first_tasks.insert(order[0].0);
    }
    assert!(first_tasks.len() > 1);
}

#[test]
fn pct_replays_and_varies() {
    let pct = Scheduling::Pct {
        depth: 3,
        steps: 12,
    };
    let orders: BTreeSet<_> = (0..32).map(|seed| interleaving(seed, pct).0).collect();
    assert!(orders.len() > 4, "only {} interleavings", orders.len());
    for seed in 0..4 {
        assert_eq!(interleaving(seed, pct), interleaving(seed, pct));
    }
}

#[test]
fn pct_orders_processes_too() {
    use compio_sim::process;

    let run = |seed: u64| {
        let mut sim = Builder::new()
            .seed(seed)
            .scheduling(Scheduling::Pct {
                depth: 1,
                steps: 100,
            })
            .build()
            .unwrap();
        sim.block_on(async {
            let order = Rc::new(RefCell::new(Vec::new()));
            for p in 0..3 {
                let order = order.clone();
                process::spawn(format!("p{p}"), move || {
                    let order = order.clone();
                    async move {
                        for _ in 0..3 {
                            order.borrow_mut().push(p);
                            yield_now().await;
                        }
                    }
                });
            }
            compio::time::sleep(std::time::Duration::from_secs(1)).await;
            order.take()
        })
        .unwrap()
    };
    let mut firsts = BTreeSet::new();
    for seed in 0..16 {
        let order = run(seed);
        // Depth 1: one process runs out before the next starts.
        for chunk in order.chunks(3) {
            assert!(
                chunk.iter().all(|p| *p == chunk[0]),
                "seed {seed}: {order:?}"
            );
        }
        assert_eq!(order, run(seed));
        firsts.insert(order[0]);
    }
    assert!(firsts.len() > 1);
}
