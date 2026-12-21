//! Lifecycle callbacks.

use std::cell::RefCell;
use std::rc::Rc;

use compio_sim::lifecycle::{self, LifecycleEvent as E};
use compio_sim::{Builder, machine, process};

/// Records every event.
fn record() -> Rc<RefCell<Vec<E>>> {
    let seen: Rc<RefCell<Vec<E>>> = Rc::default();
    let s = seen.clone();
    lifecycle::on_event(move |e| s.borrow_mut().push(*e));
    seen
}

#[test]
fn machine_events_come_in_causal_order() {
    let mut sim = Builder::new().build().unwrap();
    sim.block_on(async {
        let m = machine::add("m", machine::add_datacenter());
        let seen = record();
        let a = process::spawn_on(m, "a", std::future::pending);
        let b = process::spawn_on(m, "b", std::future::pending);
        machine::reboot(m);
        machine::wipe(m);
        // Wiping a machine that is down only wipes.
        machine::wipe(m);
        assert_eq!(
            *seen.borrow(),
            [
                E::ProcessBoot(a),
                E::ProcessBoot(b),
                E::PowerLoss(m),
                E::ProcessKill(a),
                E::ProcessKill(b),
                E::MachineBoot(m),
                E::ProcessBoot(a),
                E::ProcessBoot(b),
                E::PowerLoss(m),
                E::ProcessKill(a),
                E::ProcessKill(b),
                E::DiskWipe(m),
                E::DiskWipe(m),
            ]
        );
    })
    .unwrap();
}

#[cfg(all(compio_sim, target_os = "linux"))]
#[test]
fn a_wipe_erases_the_disk() {
    use std::time::Duration;

    use compio::time::sleep;

    let mut sim = Builder::new().build().unwrap();
    sim.block_on(async {
        let m = machine::add("m", machine::add_datacenter());
        let found: Rc<RefCell<Vec<bool>>> = Rc::default();
        let f = found.clone();
        process::spawn_on(m, "p", move || {
            let f = f.clone();
            async move {
                f.borrow_mut().push(
                    compio_sim::fs::Disk::current()
                        .snapshot()
                        .entry("/data")
                        .is_some(),
                );
                compio_sim::fs::create_dir_all("/data").unwrap();
            }
        });
        sleep(Duration::from_millis(10)).await;
        machine::reboot(m);
        sleep(Duration::from_millis(10)).await;
        machine::wipe(m);
        machine::reboot(m);
        sleep(Duration::from_millis(10)).await;
        assert_eq!(*found.borrow(), [false, true, false]);
    })
    .unwrap();
}

#[test]
fn callbacks_run_in_order_outside_any_process() {
    use std::time::Duration;

    use compio::time::sleep;

    let mut sim = Builder::new().build().unwrap();
    sim.block_on(async {
        let log: Rc<RefCell<Vec<(u8, Option<_>)>>> = Rc::default();
        for n in 0..2u8 {
            let log = log.clone();
            lifecycle::on_event(move |e| {
                if matches!(e, E::ProcessKill(_)) {
                    log.borrow_mut().push((n, process::current()));
                }
            });
        }
        // The process kills itself; the callbacks still run outside it.
        process::spawn("p", || async {
            process::kill(process::current().unwrap());
        });
        sleep(Duration::from_millis(1)).await;
        assert_eq!(*log.borrow(), [(0, None), (1, None)]);
    })
    .unwrap();
}

#[test]
fn tasks_spawned_by_callbacks_outlive_the_process() {
    use std::cell::Cell;
    use std::time::Duration;

    use compio::time::sleep;

    let mut sim = Builder::new().build().unwrap();
    sim.block_on(async {
        let ran = Rc::new(Cell::new(false));
        let r = ran.clone();
        lifecycle::on_event(move |e| {
            if matches!(e, E::ProcessKill(_)) {
                let r = r.clone();
                compio::runtime::spawn(async move {
                    sleep(Duration::from_millis(5)).await;
                    r.set(process::current().is_none());
                })
                .detach();
            }
        });
        process::spawn("p", || async {
            process::kill(process::current().unwrap());
        });
        sleep(Duration::from_millis(50)).await;
        assert!(ran.get());
    })
    .unwrap();
}

#[cfg(compio_sim)]
mod locals {
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::Duration;

    use compio::time::sleep;
    use compio_sim::process_local;

    use super::*;

    process_local! {
        static COUNT: AtomicU64 = AtomicU64::new(0);
    }

    fn bump() -> u64 {
        COUNT.with(|c| c.fetch_add(1, Ordering::Relaxed) + 1)
    }

    #[test]
    fn cores_share_process_locals_and_kill_callbacks_see_them() {
        let mut sim = Builder::new().build().unwrap();
        sim.block_on(async {
            let seen: Rc<RefCell<Vec<(&str, u64)>>> = Rc::default();
            let s = seen.clone();
            lifecycle::on_event(move |e| {
                if matches!(e, E::ProcessKill(_)) {
                    // The dying incarnation's value, still alive.
                    let v = COUNT.with(|c| c.load(Ordering::Relaxed));
                    s.borrow_mut().push(("kill", v));
                }
            });
            let s = seen.clone();
            let p = process::Builder::new("p").cores(2).spawn(move || {
                let s = s.clone();
                async move {
                    bump();
                    let s2 = s.clone();
                    process::spawn_on_core(1, async move {
                        // Core 1 sees core 0's value.
                        s2.borrow_mut().push(("core 1", bump()));
                    })
                    .await
                    .unwrap();
                    s.borrow_mut().push(("core 0", bump()));
                    std::future::pending::<()>().await;
                }
            });
            sleep(Duration::from_secs(1)).await;
            process::kill(p);
            process::restart(p);
            sleep(Duration::from_secs(1)).await;
            // The root has a value of its own; the new incarnation starts over.
            assert_eq!(bump(), 1);
            assert_eq!(
                *seen.borrow(),
                [
                    ("core 1", 2),
                    ("core 0", 3),
                    ("kill", 3),
                    ("core 1", 2),
                    ("core 0", 3),
                ]
            );
        })
        .unwrap();
    }
}

#[test]
fn a_machine_boot_callback_that_restarts_a_process_boots_it_once() {
    use std::cell::Cell;

    let mut sim = Builder::new().build().unwrap();
    sim.block_on(async {
        let m = machine::add("m", machine::add_datacenter());
        let boots = Rc::new(Cell::new(0));
        let counted = boots.clone();
        let a = process::spawn_on(m, "a", move || {
            let boots = counted.clone();
            async move {
                boots.set(boots.get() + 1);
                std::future::pending::<()>().await;
            }
        });
        lifecycle::on_event(move |e| {
            if *e == E::MachineBoot(m) {
                process::restart(a);
            }
        });
        compio::time::sleep(std::time::Duration::from_millis(1)).await;
        let seen = record();
        machine::reboot(m);
        compio::time::sleep(std::time::Duration::from_millis(1)).await;
        let a_boots = seen
            .borrow()
            .iter()
            .filter(|e| **e == E::ProcessBoot(a))
            .count();
        assert_eq!(a_boots, 1, "events: {:?}", seen.borrow());
        assert_eq!(boots.get(), 2, "main ran once per boot");
    })
    .unwrap();
}
