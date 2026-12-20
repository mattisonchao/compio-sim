//! Test specs, workloads, phases and the built-in fault workloads that work
//! without `--cfg compio_sim`.
#![allow(
    clippy::disallowed_methods,
    reason = "checks that a stuck cluster fails the run with a panic"
)]

use std::cell::RefCell;
use std::collections::BTreeSet;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::rc::Rc;
use std::time::Duration;

use compio::time::sleep;
use compio_sim::process;
use compio_sim::runner::Config;
use compio_sim::workload::faults::Attrition;
use compio_sim::workload::{
    ClusterSpec, Faults, Member, Phase, SpecTest, TestSpec, Workload, WorkloadCx, WorkloadResult,
};

/// A server that runs forever.
async fn idle(_: Member) {
    std::future::pending::<()>().await;
}

/// Records what it sees in each phase.
#[derive(Default)]
struct Recorder {
    log: Rc<RefCell<Vec<String>>>,
}

impl Workload for Recorder {
    fn name(&self) -> String {
        "Recorder".into()
    }

    async fn setup(&mut self, cx: &WorkloadCx) -> WorkloadResult {
        self.log.borrow_mut().push(format!("{:?}", cx.phase()));
        assert!(!cx.is_injecting_faults());
        Ok(())
    }

    async fn start(&mut self, cx: &WorkloadCx) -> WorkloadResult {
        self.log.borrow_mut().push(format!("{:?}", cx.phase()));
        assert!(cx.is_injecting_faults() && cx.is_running());
        // Runs past the duration: it is cut off.
        sleep(cx.duration() * 2).await;
        unreachable!("the start phase ends with its duration");
    }

    async fn check(&mut self, cx: &WorkloadCx) -> WorkloadResult {
        self.log.borrow_mut().push(format!("{:?}", cx.phase()));
        assert!(!cx.is_running());
        // Every process is up again for the checks.
        assert!(cx.all_processes().iter().all(|p| process::is_alive(*p)));
        Ok(())
    }
}

fn shape_spec() -> TestSpec {
    TestSpec::new()
        .cluster(
            ClusterSpec::new()
                .datacenters(1..=3)
                .class("server", 3..=5, idle)
                .class("proxy", 1..=1, idle),
        )
        .knob("timeout_ms", 100..=200)
        .duration(Duration::from_secs(10))
}

#[test]
fn a_spec_runs_its_phases_in_order() {
    let log = Rc::new(RefCell::new(Vec::new()));
    let mut sim = compio_sim::Builder::new().build().unwrap();
    let spec_log = log.clone();
    use compio_sim::runner::Test;
    SpecTest(move || {
        shape_spec().workload(Recorder {
            log: spec_log.clone(),
        })
    })
    .run(&mut sim)
    .unwrap();
    assert_eq!(*log.borrow(), ["Setup", "Start", "Check"]);
    assert!(sim.elapsed() >= Duration::from_secs(10));
}

/// Checks what a seed drew against the spec.
struct Shape {
    seen: Rc<RefCell<BTreeSet<(u32, usize)>>>,
}

impl Workload for Shape {
    fn name(&self) -> String {
        "Shape".into()
    }

    async fn start(&mut self, cx: &WorkloadCx) -> WorkloadResult {
        let drawn = cx.drawn();
        assert!((1..=3).contains(&drawn.datacenters));
        let servers = cx.processes("server");
        assert!((3..=5).contains(&servers.len()));
        assert_eq!(cx.processes("proxy").len(), 1);
        assert_eq!(cx.machines("server").len(), servers.len());
        assert_eq!(cx.class_of(servers[0]).as_deref(), Some("server"));
        assert!((100..=200).contains(&cx.knob("timeout_ms").unwrap()));
        assert_eq!(
            compio_sim::workload::knob("timeout_ms"),
            cx.knob("timeout_ms")
        );
        self.seen
            .borrow_mut()
            .insert((drawn.datacenters, servers.len()));
        Ok(())
    }
}

#[test]
fn each_seed_draws_its_own_shape() {
    let seen = Rc::new(RefCell::new(BTreeSet::new()));
    // Run on this thread, unlike the runner, to collect what each seed drew.
    for seed in 0..16 {
        let mut sim = compio_sim::Builder::new().seed(seed).build().unwrap();
        let seen = seen.clone();
        use compio_sim::runner::Test;
        SpecTest(move || shape_spec().workload(Shape { seen: seen.clone() }))
            .run(&mut sim)
            .unwrap();
    }
    assert!(seen.borrow().len() > 3, "{:?}", seen.borrow());
}

#[test]
fn members_know_their_names_and_peers() {
    fn spec() -> TestSpec {
        TestSpec::new().cluster(
            ClusterSpec::new().class("db", 3..=3, |me: Member| async move {
                assert_eq!(me.class(), "db");
                assert_eq!(me.name(), format!("db-{}", me.index()));
                assert_eq!(me.peers(), ["db-0", "db-1", "db-2"]);
                assert_eq!(compio_sim::machine::current(), Some(me.machine()));
            }),
        )
    }
    Config::default().run_test("members", &SpecTest(spec));
}

struct Fails;

impl Workload for Fails {
    fn name(&self) -> String {
        "Fails".into()
    }

    async fn start(&mut self, _: &WorkloadCx) -> WorkloadResult {
        Err("broken".into())
    }
}

#[test]
#[should_panic(expected = "workload `Fails` failed in the Start phase: broken")]
fn a_failing_workload_fails_the_run() {
    Config::default()
        .seeds(0..1)
        .run_test("fails", &SpecTest(|| TestSpec::new().workload(Fails)));
}

struct NeverDone;

impl Workload for NeverDone {
    fn name(&self) -> String {
        "NeverDone".into()
    }

    async fn start(&mut self, _: &WorkloadCx) -> WorkloadResult {
        Ok(())
    }

    async fn check(&mut self, _: &WorkloadCx) -> WorkloadResult {
        std::future::pending().await
    }
}

#[test]
fn a_cluster_that_does_not_recover_is_stuck() {
    let err = catch_unwind(AssertUnwindSafe(|| {
        Config::default().seeds(0..1).run_test(
            "stuck",
            &SpecTest(|| {
                TestSpec::new()
                    .cluster(ClusterSpec::new().class("s", 1..=1, idle))
                    .workload(NeverDone)
                    .liveness(Duration::from_secs(5))
            }),
        );
    }))
    .unwrap_err();
    let message = err.downcast_ref::<String>().unwrap();
    assert!(
        message.contains("stuck: the checks of [\"NeverDone\"]"),
        "{message}"
    );
    assert!(message.contains("cluster: Cluster"), "{message}");
}

/// Watches that attrition keeps a majority of servers up, and sees it act.
struct Quorum;

impl Workload for Quorum {
    fn name(&self) -> String {
        "Quorum".into()
    }

    async fn start(&mut self, cx: &WorkloadCx) -> WorkloadResult {
        let servers = cx.processes("server");
        while cx.is_running() {
            let up = servers.iter().filter(|p| process::is_alive(**p)).count();
            compio_sim::always!(
                up >= servers.len() - (servers.len() - 1) / 2,
                "a majority is up"
            );
            compio_sim::sometimes!(up < servers.len(), "a server is down");
            sleep(Duration::from_millis(100)).await;
        }
        Ok(())
    }
}

fn attrition_spec() -> TestSpec {
    TestSpec::new()
        .cluster(
            ClusterSpec::new()
                .datacenters(1..=2)
                .class("server", 3..=5, idle),
        )
        .workload(Quorum)
        .faults(
            Faults::none().fault(
                Attrition::new()
                    .interval(Duration::from_millis(100), Duration::from_secs(1))
                    .datacenters(false),
            ),
        )
        .duration(Duration::from_secs(20))
}

#[test]
fn attrition_keeps_a_majority_up() {
    Config::from_env()
        .check_coverage(true)
        .run_test("attrition_keeps_a_majority_up", &SpecTest(attrition_spec));
}

#[test]
fn every_builtin_fault_runs() {
    Config::from_env().run_test(
        "every_builtin_fault_runs",
        &SpecTest(|| {
            TestSpec::new()
                .cluster(
                    ClusterSpec::new()
                        .datacenters(1..=3)
                        .class("server", 3..=3, idle),
                )
                .workload(Quorum)
                .faults(Faults::builtin(1.0))
                .duration(Duration::from_secs(30))
        }),
    );
}

#[cfg(feature = "macros")]
#[compio_sim::test]
fn the_attribute_runs_a_spec() -> TestSpec {
    TestSpec::new()
        .cluster(ClusterSpec::new().class("server", 1..=2, idle))
        .faults(Faults::random())
        .duration(Duration::from_secs(5))
}

#[test]
fn phases_are_ordered() {
    assert!(Phase::Setup < Phase::Start && Phase::Quiescence < Phase::Check);
}

/// Watches that attrition never touches the testers.
struct TestersLive;

impl Workload for TestersLive {
    fn name(&self) -> String {
        "TestersLive".into()
    }

    async fn start(&mut self, cx: &WorkloadCx) -> WorkloadResult {
        let testers = cx.processes("tester");
        assert!(
            testers
                .iter()
                .all(|p| process::role(*p) == process::Role::Tester)
        );
        while cx.is_running() {
            compio_sim::always!(
                testers.iter().all(|p| process::is_alive(*p)),
                "every tester is up"
            );
            sleep(Duration::from_millis(50)).await;
        }
        Ok(())
    }
}

#[test]
fn attrition_never_kills_testers() {
    Config::from_env().run_test(
        "attrition_never_kills_testers",
        &SpecTest(|| {
            TestSpec::new()
                .cluster(
                    ClusterSpec::new()
                        .datacenters(1..=2)
                        .class("server", 1..=3, idle)
                        .testers("tester", 1..=3, idle),
                )
                .workload(TestersLive)
                .faults(
                    Faults::none().fault(
                        Attrition::new()
                            .interval(Duration::from_millis(50), Duration::from_millis(200)),
                    ),
                )
                .duration(Duration::from_secs(20))
        }),
    );
}

#[test]
fn sim_clients_are_testers() {
    let mut sim = compio_sim::Sim::new();
    let server = sim.host("server", std::future::pending);
    let client = sim.client("client", async {});
    sim.enter(|| {
        assert_eq!(process::role(server), process::Role::Server);
        assert_eq!(process::role(client), process::Role::Tester);
    });
    sim.run().unwrap();
}
