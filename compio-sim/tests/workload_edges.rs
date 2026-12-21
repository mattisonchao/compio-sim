//! Test specs with `--cfg compio_sim`: what quiescence undoes, the stuck
//! report and the bounds of the built-in disk faults.
#![cfg(all(compio_sim, target_os = "linux"))]

use std::cell::RefCell;
use std::future::pending;
use std::io::ErrorKind;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::rc::Rc;
use std::time::Duration;

use compio_sim::fs::{Disk, DiskFaults};
use compio_sim::runner::Test;
use compio_sim::workload::faults::DiskFailures;
use compio_sim::workload::{
    ClusterSpec, Faults, Member, SpecTest, TestSpec, Workload, WorkloadCx, WorkloadResult,
};

fn sim(seed: u64) -> compio_sim::Sim {
    compio_sim::Builder::new().seed(seed).build().unwrap()
}

/// The faults the test itself gives every disk: a slow disk, all run long.
fn own_faults() -> DiskFaults {
    DiskFaults::new().slow(1.0, Duration::from_millis(1))
}

/// Gives every disk the test's own faults in setup, and checks that they
/// are still there in the check phase.
struct OwnFaults;

impl Workload for OwnFaults {
    fn name(&self) -> String {
        "OwnFaults".into()
    }

    async fn start(&mut self, _: &WorkloadCx) -> WorkloadResult {
        Ok(())
    }

    async fn setup(&mut self, cx: &WorkloadCx) -> WorkloadResult {
        for m in cx.all_machines() {
            Disk::from_machine(m).set_faults(own_faults());
        }
        Ok(())
    }

    async fn check(&mut self, cx: &WorkloadCx) -> WorkloadResult {
        for m in cx.all_machines() {
            let faults = Disk::from_machine(m).faults();
            if faults != own_faults() {
                return Err(format!("quiescence replaced the test's faults: {faults:?}").into());
            }
        }
        Ok(())
    }
}

#[test]
fn quiescence_keeps_the_disk_faults_the_test_set_in_setup() {
    SpecTest(|| {
        TestSpec::new()
            .cluster(ClusterSpec::new().class("server", 1..=1, |_: Member| pending()))
            .workload(OwnFaults)
            .duration(Duration::from_secs(1))
    })
    .run(&mut sim(0))
    .unwrap();
}

/// What a server's write in the check phase returned, once it ran.
type WriteResult = Rc<RefCell<Option<ErrorKind>>>;

/// Limits every disk to 16 bytes more than it holds in setup; in the check
/// phase a server writes 64 bytes, which must not fit.
struct SmallDisk {
    go: Rc<RefCell<bool>>,
    wrote: WriteResult,
}

impl Workload for SmallDisk {
    fn name(&self) -> String {
        "SmallDisk".into()
    }

    async fn start(&mut self, _: &WorkloadCx) -> WorkloadResult {
        Ok(())
    }

    async fn setup(&mut self, cx: &WorkloadCx) -> WorkloadResult {
        for m in cx.all_machines() {
            let disk = Disk::from_machine(m);
            disk.create_dir_all("/data")?;
            disk.set_capacity(disk.usage() + 16);
        }
        Ok(())
    }

    async fn check(&mut self, _: &WorkloadCx) -> WorkloadResult {
        *self.go.borrow_mut() = true;
        while self.wrote.borrow().is_none() {
            compio::time::sleep(Duration::from_millis(10)).await;
        }
        match *self.wrote.borrow() {
            Some(ErrorKind::StorageFull) => Ok(()),
            other => Err(format!("a 64-byte write on a 16-byte disk gave {other:?}").into()),
        }
    }
}

#[test]
fn quiescence_keeps_the_disk_capacity_the_test_set_in_setup() {
    let go = Rc::new(RefCell::new(false));
    let wrote: WriteResult = Rc::default();
    let (main_go, main_wrote) = (go.clone(), wrote.clone());
    let (spec_go, spec_wrote) = (go, wrote);
    SpecTest(move || {
        let (go, wrote) = (main_go.clone(), main_wrote.clone());
        TestSpec::new()
            .cluster(ClusterSpec::new().class("server", 1..=1, move |_: Member| {
                let (go, wrote) = (go.clone(), wrote.clone());
                async move {
                    while !*go.borrow() {
                        compio::time::sleep(Duration::from_millis(10)).await;
                    }
                    let res = compio::fs::write("/data/big", vec![0u8; 64]).await.0;
                    // `Other` stands for success, which the check rejects.
                    *wrote.borrow_mut() = Some(res.err().map_or(ErrorKind::Other, |e| e.kind()));
                    pending::<()>().await;
                }
            }))
            .workload(SmallDisk {
                go: spec_go.clone(),
                wrote: spec_wrote.clone(),
            })
            .duration(Duration::from_secs(1))
    })
    .run(&mut sim(0))
    .unwrap();
}

/// A fault workload whose check never finishes.
struct StuckFault;

impl Workload for StuckFault {
    fn name(&self) -> String {
        "StuckFault".into()
    }

    async fn start(&mut self, _: &WorkloadCx) -> WorkloadResult {
        Ok(())
    }

    async fn check(&mut self, _: &WorkloadCx) -> WorkloadResult {
        pending().await
    }
}

#[test]
fn the_stuck_report_names_a_stuck_fault_workload() {
    #[allow(clippy::disallowed_methods, reason = "checks the failure message")]
    let outcome = catch_unwind(AssertUnwindSafe(|| {
        SpecTest(|| {
            TestSpec::new()
                .faults(Faults::none().fault(StuckFault))
                .duration(Duration::from_secs(1))
                .liveness(Duration::from_secs(5))
        })
        .run(&mut sim(0))
    }));
    let message = match outcome {
        Ok(Ok(())) => panic!("a check that never finishes passed the run"),
        Ok(Err(e)) => e.to_string(),
        Err(payload) => payload
            .downcast_ref::<String>()
            .cloned()
            .expect("a String payload"),
    };
    assert!(
        message.contains("StuckFault"),
        "the report does not name the stuck workload: {message}"
    );
}

#[test]
fn disk_failures_take_a_capacity_margin_of_u64_max() {
    // Each seed picks each disk with even odds; one of eight seeds picks it.
    for seed in 0..8 {
        SpecTest(|| {
            TestSpec::new()
                .cluster(ClusterSpec::new().class("server", 1..=1, |_: Member| pending()))
                .faults(Faults::none().fault(DiskFailures::new().capacity_margin(u64::MAX)))
                .duration(Duration::from_secs(1))
        })
        .run(&mut sim(seed))
        .unwrap();
    }
}
