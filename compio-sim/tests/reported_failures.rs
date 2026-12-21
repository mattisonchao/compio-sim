//! Failures a run must report: panics in a process's tasks, failed
//! compare-and-sets explained by an open write, a start phase with faults
//! but no workload, and hash maps a spec builds.
#![cfg(all(compio_sim, target_os = "linux"))]
#![allow(
    clippy::disallowed_methods,
    reason = "checks that a panic fails the run"
)]

use std::cell::Cell;
use std::collections::HashMap;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::rc::Rc;
use std::task::Waker;
use std::time::Duration;

use compio::time::sleep;
use compio_sim::linearizability::{History, KvOp, KvRet, check_kv};
use compio_sim::runner::Config;
use compio_sim::workload::faults::Attrition;
use compio_sim::workload::{
    ClusterSpec, Faults, Member, SpecTest, TestSpec, Workload, WorkloadCx, WorkloadResult,
};
use compio_sim::{Builder, process};

/// A flag one task sets and another awaits.
#[derive(Clone, Default)]
struct Flag(Rc<(Cell<bool>, Cell<Option<Waker>>)>);

impl Flag {
    fn set(&self) {
        self.0.0.set(true);
        if let Some(waker) = self.0.1.take() {
            waker.wake();
        }
    }

    async fn wait(&self) {
        std::future::poll_fn(|cx| {
            if self.0.0.get() {
                std::task::Poll::Ready(())
            } else {
                self.0.1.set(Some(cx.waker().clone()));
                std::task::Poll::Pending
            }
        })
        .await;
    }
}

#[test]
fn a_process_that_panics_after_waking_the_test_fails_it() {
    for seed in 0..4 {
        let mut sim = Builder::new().seed(seed).build().unwrap();
        let result = catch_unwind(AssertUnwindSafe(|| {
            sim.block_on(async {
                let flag = Flag::default();
                let set = flag.clone();
                process::spawn("bad", move || {
                    let set = set.clone();
                    async move {
                        set.set();
                        panic!("after waking the test");
                    }
                });
                flag.wait().await;
            })
        }));
        assert!(result.is_err(), "seed {seed}: the panic was lost");
    }
}

#[test]
fn a_panic_in_a_detached_task_of_a_process_fails_the_run() {
    let mut sim = Builder::new().build().unwrap();
    let result = catch_unwind(AssertUnwindSafe(|| {
        sim.block_on(async {
            process::spawn("p", || async {
                compio::runtime::spawn(async { panic!("in a background task") }).detach();
                sleep(Duration::from_secs(10)).await;
            });
            sleep(Duration::from_secs(20)).await;
        })
    }));
    assert!(result.is_err(), "the background task's panic was lost");
}

#[test]
fn a_panic_in_a_detached_task_of_the_test_body_fails_the_run() {
    let mut sim = Builder::new().build().unwrap();
    let result = catch_unwind(AssertUnwindSafe(|| {
        sim.block_on(async {
            compio::runtime::spawn(async { panic!("in a background task") }).detach();
            sleep(Duration::from_secs(1)).await;
        })
    }));
    assert!(result.is_err(), "the background task's panic was lost");
}

#[test]
fn a_join_handle_dropped_after_its_task_panicked_fails_the_run() {
    let mut sim = Builder::new().build().unwrap();
    let result = catch_unwind(AssertUnwindSafe(|| {
        sim.block_on(async {
            let task = compio::runtime::spawn(async { panic!("before the drop") });
            // Let the task panic while its handle is still held.
            sleep(Duration::from_secs(1)).await;
            drop(task);
            sleep(Duration::from_secs(1)).await;
        })
    }));
    assert!(result.is_err(), "the panic was dropped unread and lost");
}

#[test]
fn a_panic_the_program_awaits_and_handles_does_not_fail_the_run() {
    let mut sim = Builder::new().build().unwrap();
    sim.block_on(async {
        let task = compio::runtime::spawn(async { panic!("handled by the awaiter") });
        let err = task.await.expect_err("the task panicked");
        assert!(
            matches!(err, compio::runtime::JoinError::Panicked(_)),
            "the awaiter sees the panic"
        );
    })
    .expect("a panic the program handles is not a failure");
}

#[test]
fn a_failed_cas_explained_by_an_open_write_is_linearizable() {
    let h: History<KvOp<&str, u32>, KvRet<u32>> = History::new();
    drop(h.invoke(1, KvOp::Write("a", 2)));
    h.invoke(2, KvOp::Cas("a", None, 3))
        .complete(KvRet::Cas(false));
    assert_eq!(check_kv(&h), Ok(()));

    let h: History<KvOp<&str, u32>, KvRet<u32>> = History::new();
    h.invoke(1, KvOp::Write("a", 1)).complete(KvRet::Write);
    drop(h.invoke(1, KvOp::Write("a", 2)));
    h.invoke(2, KvOp::Cas("a", Some(1), 3))
        .complete(KvRet::Cas(false));
    assert_eq!(check_kv(&h), Ok(()));

    // With nothing that could have changed the value, the failure is still
    // a violation.
    let h: History<KvOp<&str, u32>, KvRet<u32>> = History::new();
    h.invoke(1, KvOp::Write("a", 1)).complete(KvRet::Write);
    h.invoke(2, KvOp::Cas("a", Some(1), 3))
        .complete(KvRet::Cas(false));
    assert!(check_kv(&h).is_err(), "an unexplained failed CAS");
}

/// A server that runs forever.
async fn idle(_: Member) {
    std::future::pending::<()>().await;
}

/// A fault workload that injects nothing and checks that the start phase
/// lasted the spec's duration.
struct LastsTheDuration;

impl Workload for LastsTheDuration {
    fn name(&self) -> String {
        "LastsTheDuration".into()
    }

    async fn start(&mut self, _cx: &WorkloadCx) -> WorkloadResult {
        Ok(())
    }

    async fn check(&mut self, cx: &WorkloadCx) -> WorkloadResult {
        assert!(
            compio_sim::time::elapsed() >= cx.duration(),
            "the start phase ended at {:?}, before its {:?}",
            compio_sim::time::elapsed(),
            cx.duration()
        );
        Ok(())
    }
}

#[test]
fn faults_run_for_the_duration_without_a_workload() {
    Config::default().seeds(0..2).run_test(
        "faults_without_a_workload",
        &SpecTest(|| {
            TestSpec::new()
                .cluster(ClusterSpec::new().class("server", 3..=3, idle))
                .faults(
                    Faults::none()
                        .fault(LastsTheDuration)
                        .fault(Attrition::new()),
                )
                .duration(Duration::from_secs(10))
        }),
    );
}

#[test]
fn a_spec_that_builds_a_hash_map_passes_the_determinism_check() {
    Config::default()
        .seeds(0..2)
        .check_determinism(true)
        .run_test(
            "spec_with_a_hash_map",
            &SpecTest(|| {
                let _peers: HashMap<u8, u8> = HashMap::new();
                TestSpec::new()
                    .cluster(ClusterSpec::new().class("server", 1..=1, idle))
                    .duration(Duration::from_secs(1))
            }),
        );
}

#[test]
fn builder_defaults_that_build_a_hash_map_pass_the_determinism_check() {
    Config::default()
        .seeds(0..2)
        .check_determinism(true)
        .configure(|_| {
            let _settings: HashMap<u8, u8> = HashMap::new();
        })
        .run_test(
            "defaults_with_a_hash_map",
            &SpecTest(|| {
                TestSpec::new()
                    .cluster(ClusterSpec::new().class("server", 1..=1, idle))
                    .duration(Duration::from_secs(1))
            }),
        );
}
