//! Lifecycle callbacks.

use std::{cell::RefCell, rc::Rc};

use compio_sim::{
    Builder,
    lifecycle::{self, LifecycleEvent as E},
    machine, process,
};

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
