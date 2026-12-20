//! `core_local!`: one value per simulated core with `--cfg compio_sim`, the
//! plain `thread_local!` otherwise.
#![allow(
    clippy::disallowed_methods,
    reason = "checks that outside a simulation each real thread has its own value"
)]

use std::cell::Cell;

use compio_sim::{Builder, core_local};

core_local! {
    static COUNT: Cell<u64> = const { Cell::new(0) };
}

fn bump() -> u64 {
    COUNT.with(|c| {
        c.set(c.get() + 1);
        c.get()
    })
}

#[test]
fn outside_a_simulation_each_thread_has_its_own_value() {
    let _sim = Builder::new().build().unwrap();
    assert_eq!(bump(), 1);
    assert_eq!(bump(), 2);
    assert_eq!(std::thread::spawn(bump).join().unwrap(), 1);
    assert_eq!(bump(), 3);
}

/// Without the cfg, every core of a simulation shares the thread-local.
#[cfg(not(compio_sim))]
#[test]
fn without_the_cfg_cores_share_the_thread_local() {
    use compio_sim::process;

    let mut sim = Builder::new().build().unwrap();
    sim.block_on(async {
        let p = process::Builder::new("p").cores(2).spawn(|| async {
            assert_eq!(bump(), 1);
            let on_1 = process::spawn_on_core(1, async { bump() }).await.unwrap();
            assert_eq!(on_1, 2);
        });
        compio::time::sleep(std::time::Duration::from_secs(1)).await;
        assert!(process::is_alive(p));
        assert_eq!(bump(), 3);
    })
    .unwrap();
}

#[cfg(compio_sim)]
mod simulated {
    use std::cell::RefCell;
    use std::rc::Rc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    use compio::time::sleep;
    use compio_sim::lifecycle::{self, LifecycleEvent};
    use compio_sim::{Builder, core_local, process};

    use super::bump;

    type Seen = Rc<RefCell<Vec<(&'static str, u64)>>>;

    /// What each core held in its registry, by core.
    type Held = Vec<(usize, Vec<u64>)>;

    #[test]
    fn each_core_of_a_process_has_its_own_value() {
        let mut sim = Builder::new().build().unwrap();
        let seen = sim
            .block_on(async {
                let seen: Seen = Rc::default();
                let s = seen.clone();
                process::Builder::new("p").cores(3).spawn(move || {
                    let s = s.clone();
                    async move {
                        bump();
                        s.borrow_mut().push(("core 0", bump()));
                        for (core, name) in [(1, "core 1"), (2, "core 2")] {
                            let s = s.clone();
                            process::spawn_on_core(core, async move {
                                assert_eq!(compio_sim::core_index(), Some(core));
                                s.borrow_mut().push((name, bump()));
                            })
                            .await
                            .unwrap();
                        }
                        let s2 = s.clone();
                        process::spawn_on_core(1, async move {
                            s2.borrow_mut().push(("core 1", bump()));
                        })
                        .await
                        .unwrap();
                        s.borrow_mut().push(("core 0", bump()));
                    }
                });
                sleep(Duration::from_secs(1)).await;
                seen.borrow().clone()
            })
            .unwrap();
        assert_eq!(
            seen,
            [
                ("core 0", 2),
                ("core 1", 1),
                ("core 2", 1),
                ("core 1", 2),
                ("core 0", 3),
            ]
        );
    }

    #[test]
    fn processes_and_machines_have_their_own_values() {
        let mut sim = Builder::new().build().unwrap();
        sim.block_on(async {
            let seen: Seen = Rc::default();
            let main = |name: &'static str, seen: Seen| {
                move || {
                    let seen = seen.clone();
                    async move {
                        bump();
                        seen.borrow_mut().push((name, bump()));
                    }
                }
            };
            let a = process::spawn("a", main("a", seen.clone()));
            // `b` shares a's machine, `c` has one of its own.
            process::spawn_on(a.machine(), "b", main("b", seen.clone()));
            process::spawn("c", main("c", seen.clone()));
            sleep(Duration::from_secs(1)).await;
            // The code outside any process has a value of its own.
            assert_eq!(bump(), 1);
            let mut seen = seen.borrow().clone();
            seen.sort();
            assert_eq!(seen, [("a", 2), ("b", 2), ("c", 2)]);
        })
        .unwrap();
    }

    /// A core-local value that counts its drops in `self.0`. Each test that
    /// counts drops has its own counter and its own guard, since the harness
    /// runs tests on parallel threads and one test's drops must not land
    /// between another's read and its assert.
    struct CountsDrops(&'static AtomicUsize);

    impl Drop for CountsDrops {
        fn drop(&mut self) {
            self.0.fetch_add(1, Ordering::Relaxed);
        }
    }

    static KILL_DROPS: AtomicUsize = AtomicUsize::new(0);
    static STOP_DROPS: AtomicUsize = AtomicUsize::new(0);

    core_local! {
        static KILL_GUARD: CountsDrops = CountsDrops(&KILL_DROPS);
        static STOP_GUARD: CountsDrops = CountsDrops(&STOP_DROPS);
    }

    #[test]
    fn a_kill_drops_the_values_of_every_core_and_a_restart_starts_over() {
        let mut sim = Builder::new().build().unwrap();
        sim.block_on(async {
            let seen: Seen = Rc::default();
            let s = seen.clone();
            let p = process::Builder::new("p").cores(2).spawn(move || {
                let s = s.clone();
                async move {
                    KILL_GUARD.with(|_| ());
                    s.borrow_mut().push(("core 0", bump()));
                    let s2 = s.clone();
                    process::spawn_on_core(1, async move {
                        KILL_GUARD.with(|_| ());
                        s2.borrow_mut().push(("core 1", bump()));
                    })
                    .await
                    .unwrap();
                    std::future::pending::<()>().await;
                }
            });
            sleep(Duration::from_secs(1)).await;
            let before = KILL_DROPS.load(Ordering::Relaxed);
            process::kill(p);
            assert_eq!(KILL_DROPS.load(Ordering::Relaxed), before + 2);
            process::restart(p);
            sleep(Duration::from_secs(1)).await;
            assert_eq!(
                *seen.borrow(),
                [("core 0", 1), ("core 1", 1), ("core 0", 1), ("core 1", 1)]
            );
        })
        .unwrap();
    }

    #[test]
    fn stopping_a_core_drops_only_its_values() {
        let mut sim = Builder::new().build().unwrap();
        let seen = sim
            .block_on(async {
                let seen: Seen = Rc::default();
                let s = seen.clone();
                process::Builder::new("p").cores(2).spawn(move || {
                    let s = s.clone();
                    async move {
                        let on_core_1 = |s: Seen| async move {
                            STOP_GUARD.with(|_| ());
                            bump();
                            s.borrow_mut().push(("core 1", bump()));
                        };
                        bump();
                        process::spawn_on_core(1, on_core_1(s.clone()))
                            .await
                            .unwrap();
                        let me = process::current().unwrap();
                        let before = STOP_DROPS.load(Ordering::Relaxed);
                        me.stop_core(1);
                        assert_eq!(STOP_DROPS.load(Ordering::Relaxed), before + 1);
                        me.start_core(1);
                        process::spawn_on_core(1, on_core_1(s.clone()))
                            .await
                            .unwrap();
                        // Core 0 kept its value.
                        s.borrow_mut().push(("core 0", bump()));
                    }
                });
                sleep(Duration::from_secs(1)).await;
                seen.borrow().clone()
            })
            .unwrap();
        assert_eq!(seen, [("core 1", 2), ("core 1", 2), ("core 0", 2)]);
    }

    #[test]
    fn kill_callbacks_see_the_values_of_core_0() {
        let mut sim = Builder::new().build().unwrap();
        sim.block_on(async {
            let at_kill = Rc::new(RefCell::new(None));
            let k = at_kill.clone();
            lifecycle::on_event(move |e| {
                if matches!(e, LifecycleEvent::ProcessKill(_)) {
                    *k.borrow_mut() = Some(super::COUNT.with(|c| c.get()));
                }
            });
            let p = process::Builder::new("p").cores(2).spawn(|| async {
                bump();
                bump();
                process::spawn_on_core(1, async { bump() }).await.unwrap();
                std::future::pending::<()>().await;
            });
            sleep(Duration::from_secs(1)).await;
            process::kill(p);
            assert_eq!(*at_kill.borrow(), Some(2));
        })
        .unwrap();
    }

    #[test]
    fn simulations_do_not_share_values() {
        for _ in 0..2 {
            let mut sim = Builder::new().build().unwrap();
            assert_eq!(sim.block_on(async { bump() }).unwrap(), 1);
        }
    }

    core_local! {
        /// What each core drew, as a per-thread registry would hold it.
        static DRAWN: RefCell<Vec<u64>> = const { RefCell::new(Vec::new()) };
    }

    /// Cores fill their registries with seeded draws at seeded times, and
    /// report what they hold.
    async fn fill_registries() -> Held {
        let seen: Rc<RefCell<Held>> = Rc::default();
        let s = seen.clone();
        process::Builder::new("p").cores(4).spawn(move || {
            let s = s.clone();
            async move {
                let mut tasks = Vec::new();
                for core in 0..4 {
                    let s = s.clone();
                    tasks.push(process::spawn_on_core(core, async move {
                        for _ in 0..8 {
                            sleep(Duration::from_millis(compio_sim::rand::below(50))).await;
                            DRAWN.with(|d| d.borrow_mut().push(compio_sim::rand::below(1000)));
                        }
                        let held = DRAWN.with(|d| d.borrow().clone());
                        assert_eq!(held.len(), 8, "core {core} saw another core's draws");
                        s.borrow_mut().push((core, held));
                    }));
                }
                for task in tasks {
                    task.await.unwrap();
                }
            }
        });
        sleep(Duration::from_secs(10)).await;
        let held = seen.borrow().clone();
        assert_eq!(held.len(), 4);
        held
    }

    #[test]
    fn core_locals_replay_from_the_seed() {
        for seed in 0..8 {
            let run = || {
                let mut sim = Builder::new().seed(seed).build().unwrap();
                let held = sim.block_on(fill_registries()).unwrap();
                (held, sim.trace())
            };
            assert_eq!(run(), run());
        }
    }

    /// Swept over seeds by `just sim-test`, which checks that each replays.
    #[compio_sim::test]
    async fn core_local_registries() {
        fill_registries().await;
    }
}
