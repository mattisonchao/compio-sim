//! Names of machines and processes: reading them back, looking handles up by
//! name, and the names the trace keeps.

use compio_sim::{Builder, Event, Sim, machine, process};

fn sim(seed: u64) -> Sim {
    Builder::new().seed(seed).build().unwrap()
}

#[test]
fn names_round_trip() {
    let mut sim = sim(0);
    sim.block_on(async {
        let dc = machine::add_datacenter();
        let host = machine::add("db-1", dc);
        assert_eq!(host.name(), "db-1");
        let server = process::spawn_on(host, "server", std::future::pending);
        assert_eq!(server.name(), "server");
        // A process with a machine of its own names the machine after itself.
        let client = process::Builder::new("client").spawn(|| async {});
        assert_eq!(client.name(), "client");
        assert_eq!(client.machine().name(), "client");
    })
    .unwrap();
}

#[test]
fn handles_are_found_by_name() {
    let mut sim = sim(0);
    sim.block_on(async {
        let dc = machine::add_datacenter();
        let a = machine::add("node-1", dc);
        let b = machine::add("node-2", dc);
        let leader = process::spawn_on(b, "leader", std::future::pending);
        let follower = process::spawn_on(a, "follower", std::future::pending);
        assert_eq!(machine::by_name("node-1"), Some(a));
        assert_eq!(machine::by_name("node-2"), Some(b));
        assert_eq!(machine::by_name("node-3"), None);
        assert_eq!(process::by_name("leader"), Some(leader));
        assert_eq!(process::by_name("follower"), Some(follower));
        assert_eq!(process::by_name("node-1"), None);
        // A dead process and a machine that is down keep their names.
        process::kill(leader);
        machine::kill(a);
        assert_eq!(process::by_name("leader"), Some(leader));
        assert_eq!(machine::by_name("node-1"), Some(a));
    })
    .unwrap();
}

#[test]
fn a_shared_name_finds_the_first_handle() {
    let mut sim = sim(0);
    sim.block_on(async {
        let first = process::spawn("worker", std::future::pending);
        let second = process::spawn("worker", std::future::pending);
        assert_ne!(first, second);
        assert_eq!(process::by_name("worker"), Some(first));
        assert_eq!(machine::by_name("worker"), Some(first.machine()));
    })
    .unwrap();
}

#[test]
fn empty_names_get_stable_defaults() {
    let names = |seed| {
        let mut sim = sim(seed);
        sim.block_on(async {
            let dc = machine::add_datacenter();
            machine::add("named", dc);
            let host = machine::add("", dc);
            let p = process::spawn_on(host, "", || async {});
            let q = process::spawn("", || async {});
            assert_eq!(machine::by_name(&host.name()), Some(host));
            assert_eq!(process::by_name(&q.name()), Some(q));
            (host.name(), p.name(), q.name(), q.machine().name())
        })
        .unwrap()
    };
    // A process with no name and no machine names its machine after the
    // machine's own number, not the process's.
    let expected = (
        "machine-1".to_owned(),
        "process-0".to_owned(),
        "process-1".to_owned(),
        "machine-2".to_owned(),
    );
    for seed in 0..8 {
        assert_eq!(names(seed), expected, "seed {seed}");
    }
}

#[test]
fn the_trace_keeps_the_names() {
    let run = |seed| {
        let mut sim = sim(seed);
        let (host, server) = sim
            .block_on(async {
                let dc = machine::add_datacenter();
                let host = machine::add("db-1", dc);
                let server = process::Builder::new("server")
                    .machine(host)
                    .cores(2)
                    .spawn(std::future::pending);
                server.stop_core(1);
                (host, server)
            })
            .unwrap();
        (sim.trace(), host, server)
    };
    let (trace, host, server) = run(3);
    assert_eq!(trace.machine_name(host), Some("db-1"));
    assert_eq!(trace.process_name(server), Some("server"));
    let stop = trace
        .events()
        .iter()
        .position(|e| matches!(e, Event::CoreStop { .. }))
        .unwrap();
    assert_eq!(
        trace.describe(&trace.events()[stop]).to_string(),
        "stop core 1 of process 0 (\"server\" on \"db-1\")"
    );
    let shown = trace.to_string();
    assert!(
        shown.contains("stop core 1 of process 0 (\"server\" on \"db-1\")"),
        "{shown}"
    );
    // Names replay with the seed.
    assert_eq!(trace, run(3).0);
}
