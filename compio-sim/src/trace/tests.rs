use std::time::Duration;

use super::*;

fn trace(events: &[Event]) -> Trace {
    let mut trace = Trace::default();
    for event in events {
        trace.push(*event);
    }
    trace
}

#[test]
fn hash_depends_on_order_and_kind() {
    let a = Event::Random {
        stream: Stream::User,
        value: 1,
    };
    let b = Event::Random {
        stream: Stream::User,
        value: 2,
    };
    let t = Event::Advance {
        to: Duration::from_nanos(1),
    };
    assert_eq!(trace(&[a, b]).digest(), trace(&[a, b]).digest());
    assert_ne!(trace(&[a, b]).digest(), trace(&[b, a]).digest());
    assert_ne!(trace(&[a]).digest(), trace(&[t]).digest());
    assert_ne!(trace(&[]).digest(), trace(&[a]).digest());
}

#[test]
fn a_name_changes_the_hash_of_a_site() {
    let site = |name| Event::Buggify {
        name,
        file: "src/wal.rs",
        line: 3,
        column: 9,
        fired: true,
    };
    assert_ne!(
        trace(&[site(None)]).digest(),
        trace(&[site(Some("wal-read"))]).digest()
    );
    assert_ne!(
        trace(&[site(Some("a"))]).digest(),
        trace(&[site(Some("b"))]).digest()
    );
    assert_eq!(site(None).to_string(), "buggify at src/wal.rs:3:9 fired");
    assert_eq!(
        site(Some("wal-read")).to_string(),
        "buggify at \"wal-read\" (src/wal.rs:3:9) fired"
    );
}

#[test]
fn divergence_finds_first_difference() {
    let a = Event::Random {
        stream: Stream::User,
        value: 1,
    };
    let b = Event::Random {
        stream: Stream::User,
        value: 2,
    };
    assert_eq!(trace(&[a, b]).first_divergence(&trace(&[a, b])), None);
    assert_eq!(
        trace(&[a, a]).first_divergence(&trace(&[a, b])),
        Some(Divergence {
            step: 1,
            left: Some(a),
            right: Some(b)
        })
    );
    assert_eq!(
        trace(&[a]).first_divergence(&trace(&[a, b])),
        Some(Divergence {
            step: 1,
            left: None,
            right: Some(b)
        })
    );
}

#[test]
fn a_divergence_names_the_processes_it_is_about() {
    let mut named = Trace::default();
    named.name_machine(Machine(0), "db-1");
    named.name_process(Process(0), "server", Machine(0));
    let stop = Event::CoreStop {
        process: Process(0),
        core: 1,
    };
    let start = Event::CoreStart {
        process: Process(0),
        core: 1,
    };
    let divergence = Divergence {
        step: 0,
        left: Some(stop),
        right: Some(start),
    };
    assert_eq!(
        named.names_in(&divergence),
        " (process 0 is \"server\" on \"db-1\")"
    );
    let unnamed = Divergence {
        step: 0,
        left: Some(Event::Entropy { len: 1 }),
        right: None,
    };
    assert_eq!(named.names_in(&unnamed), "");
    assert_eq!(Trace::default().names_in(&divergence), "");
    assert_eq!(
        named.describe(&stop).to_string(),
        "stop core 1 of process 0 (\"server\" on \"db-1\")"
    );
}

#[test]
fn a_bounded_trace_keeps_the_digest_and_the_newest_events() {
    let events: Vec<Event> = (0..1000u64)
        .map(|value| Event::Random {
            stream: Stream::User,
            value,
        })
        .collect();
    let full = trace(&events);
    let mut bounded = Trace::bounded();
    for event in &events {
        let origin = Origin {
            actor: Actor::default(),
            site: None,
            spawned: None,
        };
        bounded.push_with(*event, origin);
    }
    assert_eq!(bounded.digest(), full.digest());
    assert!(bounded.len() >= BOUNDED_EVENTS && bounded.len() < 2 * BOUNDED_EVENTS);
    assert_eq!(
        bounded.events(),
        &full.events()[full.len() - bounded.len()..]
    );
    assert!(
        bounded.origin(0).is_none(),
        "a bounded trace keeps no origins"
    );
}

/// The events a long simulation holds, bounded or not, and its digest.
fn long_run(bounded: bool) -> (usize, u64) {
    let mut builder = crate::Builder::new();
    builder.seed(11);
    if bounded {
        builder.bounded_trace();
    }
    let mut sim = builder.build().expect("a simulation");
    sim.block_on(async {
        for _ in 0..20_000 {
            let _ = crate::rand::below(10);
            compio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .expect("the run ends");
    let trace = sim.trace();
    (trace.len(), trace.digest())
}

#[test]
fn a_long_bounded_run_holds_a_bounded_number_of_events() {
    let (full_len, full_digest) = long_run(false);
    let (len, digest) = long_run(true);
    assert!(full_len > 20_000, "the run makes many events: {full_len}");
    assert!(len < 2 * BOUNDED_EVENTS, "it holds {len} events");
    assert_eq!(digest, full_digest);
}

#[test]
fn the_determinism_check_keeps_every_event_of_a_bounded_trace() {
    let mut builder = crate::Builder::new();
    builder.seed(3).bounded_trace().check_determinism(true);
    let mut sim = builder.build().expect("a simulation");
    sim.block_on(async {
        for _ in 0..500 {
            let _ = crate::rand::below(10);
        }
    })
    .expect("the run ends");
    assert!(sim.trace().len() >= 500);
}
