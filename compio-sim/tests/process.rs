//! Tests of simulated processes.

use std::{
    cell::{Cell, RefCell},
    panic::{AssertUnwindSafe, catch_unwind},
    rc::Rc,
    time::Duration,
};

use compio::{runtime::JoinError, time::sleep};
use compio_sim::{Builder, Sim, process};

fn sim(seed: u64) -> Sim {
    Builder::new().seed(seed).build().unwrap()
}

/// Sets a flag when dropped.
struct DropFlag(Rc<Cell<bool>>);

impl Drop for DropFlag {
    fn drop(&mut self) {
        self.0.set(true);
    }
}

#[test]
fn tasks_belong_to_their_process() {
    let mut sim = sim(0);
    sim.block_on(async {
        assert_eq!(process::current(), None);
        let seen = Rc::new(RefCell::new(Vec::new()));
        let a = {
            let seen = seen.clone();
            process::spawn("a", move || {
                let seen = seen.clone();
                async move {
                    seen.borrow_mut().push(("main", process::current()));
                    let seen2 = seen.clone();
                    compio::runtime::spawn(async move {
                        seen2.borrow_mut().push(("child", process::current()));
                    })
                    .await
                    .unwrap();
                }
            })
        };
        let b = process::spawn("b", || async {});
        assert_ne!(a, b);
        assert_eq!((a.id(), b.id()), (0, 1));
        sleep(Duration::from_millis(1)).await;

        let mut seen = seen.take();
        seen.sort();
        assert_eq!(seen, [("child", Some(a)), ("main", Some(a))]);
        assert!(process::is_alive(a));
    })
    .unwrap();
}

#[test]
fn kill_drops_every_task_of_the_process() {
    for seed in 0..8 {
        let mut sim = sim(seed);
        sim.block_on(async {
            let dropped = Rc::new(Cell::new(false));
            let woke = Rc::new(Cell::new(false));
            let (tx, rx) = std::sync::mpsc::channel();

            let server = {
                let (dropped, woke) = (dropped.clone(), woke.clone());
                process::spawn("server", move || {
                    let (dropped, woke, tx) = (dropped.clone(), woke.clone(), tx.clone());
                    async move {
                        let guard = DropFlag(dropped.clone());
                        // A worker parked on a long timer.
                        let worker = compio::runtime::spawn(async move {
                            let _guard = guard;
                            sleep(Duration::from_secs(3600)).await;
                            woke.set(true);
                        });
                        tx.send(worker).unwrap();
                        sleep(Duration::from_secs(3600)).await;
                        unreachable!("killed first");
                    }
                })
            };
            let bystander = compio::runtime::spawn(async {
                sleep(Duration::from_secs(2)).await;
                "still here"
            });

            sleep(Duration::from_secs(1)).await;
            let worker = rx.try_recv().unwrap();
            process::kill(server);
            assert!(!process::is_alive(server));
            assert!(matches!(worker.await, Err(JoinError::Cancelled)));
            assert!(dropped.get(), "the worker's future was dropped");
            assert!(!woke.get());
            assert_eq!(bystander.await.unwrap(), "still here");
            // Killing a dead process does nothing.
            process::kill(server);
            // Nothing of the server is left to wake up.
            sleep(Duration::from_secs(7200)).await;
            assert!(!woke.get());
            assert_eq!(compio::runtime::Runtime::current().num_alive_tasks(), 0);
        })
        .unwrap();
    }
}

#[test]
fn restart_boots_a_new_incarnation() {
    let mut sim = sim(0);
    sim.block_on(async {
        let boots = Rc::new(Cell::new(0));
        let ticks = Rc::new(Cell::new(0));
        let p = {
            let (boots, ticks) = (boots.clone(), ticks.clone());
            process::spawn("ticker", move || {
                boots.set(boots.get() + 1);
                let ticks = ticks.clone();
                async move {
                    loop {
                        sleep(Duration::from_secs(1)).await;
                        ticks.set(ticks.get() + 1);
                    }
                }
            })
        };
        sleep(Duration::from_millis(3500)).await;
        assert_eq!((boots.get(), ticks.get()), (1, 3));

        process::restart(p);
        assert!(process::is_alive(p));
        sleep(Duration::from_millis(2500)).await;
        // Only the new incarnation ticks, starting from its boot.
        assert_eq!((boots.get(), ticks.get()), (2, 5));

        process::kill(p);
        sleep(Duration::from_secs(10)).await;
        assert_eq!(ticks.get(), 5);
        process::restart(p);
        sleep(Duration::from_millis(1500)).await;
        assert_eq!((boots.get(), ticks.get()), (3, 6));
    })
    .unwrap();
}

#[test]
fn a_process_can_kill_itself() {
    let mut sim = sim(0);
    sim.block_on(async {
        let after = Rc::new(Cell::new(false));
        let p = {
            let after = after.clone();
            process::spawn("doomed", move || {
                let after = after.clone();
                async move {
                    process::kill(process::current().unwrap());
                    sleep(Duration::from_millis(1)).await;
                    after.set(true);
                }
            })
        };
        sleep(Duration::from_secs(1)).await;
        assert!(!process::is_alive(p));
        assert!(!after.get());
    })
    .unwrap();
}

#[test]
fn a_panicking_process_fails_the_simulation() {
    let mut sim = sim(0);
    let result = catch_unwind(AssertUnwindSafe(|| {
        sim.block_on(async {
            process::spawn("bad", || async {
                sleep(Duration::from_secs(1)).await;
                panic!("process failed");
            });
            sleep(Duration::from_secs(10)).await;
        })
    }));
    let payload = result.unwrap_err();
    assert_eq!(payload.downcast_ref::<&str>(), Some(&"process failed"));
}

#[test]
fn process_functions_need_a_simulation() {
    let result = catch_unwind(process::current);
    assert!(result.is_err());
}

/// Lets every other runnable task run before this one runs again.
async fn yield_now() {
    let mut yielded = false;
    std::future::poll_fn(|cx| {
        if yielded {
            std::task::Poll::Ready(())
        } else {
            yielded = true;
            cx.waker().wake_by_ref();
            std::task::Poll::Pending
        }
    })
    .await
}

/// Three processes take three steps each; returns the order of the steps.
fn process_interleaving(seed: u64) -> Vec<(u32, u32)> {
    let mut sim = sim(seed);
    sim.block_on(async {
        let order = Rc::new(RefCell::new(Vec::new()));
        for p in 0..3 {
            let order = order.clone();
            process::spawn(format!("p{p}"), move || {
                let order = order.clone();
                async move {
                    for step in 0..3 {
                        order.borrow_mut().push((p, step));
                        yield_now().await;
                    }
                }
            });
        }
        sleep(Duration::from_secs(1)).await;
        order.take()
    })
    .unwrap()
}

#[test]
fn processes_interleave_by_the_seed() {
    let orders: std::collections::BTreeSet<_> = (0..16).map(process_interleaving).collect();
    assert!(orders.len() > 4, "only {} interleavings", orders.len());
    for seed in 0..4 {
        assert_eq!(process_interleaving(seed), process_interleaving(seed));
    }
}

#[test]
fn the_root_can_wake_a_process() {
    let mut sim = sim(0);
    sim.block_on(async {
        let slot: Rc<RefCell<(Option<u32>, Option<std::task::Waker>)>> = Rc::default();
        let got = Rc::new(Cell::new(None));
        {
            let (slot, got) = (slot.clone(), got.clone());
            process::spawn("waiter", move || {
                let (slot, got) = (slot.clone(), got.clone());
                async move {
                    let value = std::future::poll_fn(|cx| {
                        let mut slot = slot.borrow_mut();
                        match slot.0.take() {
                            Some(v) => std::task::Poll::Ready(v),
                            None => {
                                slot.1 = Some(cx.waker().clone());
                                std::task::Poll::Pending
                            }
                        }
                    })
                    .await;
                    got.set(Some(value));
                }
            });
        }
        sleep(Duration::from_secs(1)).await;
        assert_eq!(got.get(), None);
        let waker = {
            let mut slot = slot.borrow_mut();
            slot.0 = Some(42);
            slot.1.take().unwrap()
        };
        waker.wake();
        sleep(Duration::from_millis(1)).await;
        assert_eq!(got.get(), Some(42));
    })
    .unwrap();
}
