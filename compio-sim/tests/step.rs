//! Stepping a simulation by slices of virtual time with `Sim::step`.

use std::cell::Cell;
use std::rc::Rc;
use std::time::Duration;

use compio::time::sleep;
use compio_sim::{Builder, Error, Sim, Trace, on_fresh_thread};

/// A server that wakes at random times and two clients that sleep random
/// times and spawn tasks; with `--cfg compio_sim` a client also talks to the
/// server over TCP.
fn cluster(sim: &mut Sim) {
    sim.host("server", || async {
        #[cfg(compio_sim)]
        compio::runtime::spawn(echo()).detach();
        loop {
            sleep(Duration::from_millis(compio_sim::rand::below(700))).await;
        }
    });
    for name in ["a", "b"] {
        sim.client(name, async {
            for _ in 0..8 {
                let ms = compio_sim::rand::below(900);
                compio::runtime::spawn(sleep(Duration::from_millis(ms / 2))).detach();
                sleep(Duration::from_millis(ms)).await;
            }
        });
    }
    #[cfg(compio_sim)]
    sim.client("talker", talk());
}

#[cfg(compio_sim)]
async fn echo() {
    use compio::io::{AsyncReadExt, AsyncWriteExt};

    let listener = compio::net::TcpListener::bind("0.0.0.0:80").await.unwrap();
    loop {
        let (mut conn, _) = listener.accept().await.unwrap();
        compio::runtime::spawn(async move {
            let compio::BufResult(Ok(_), buf) = conn.read_to_end(Vec::new()).await else {
                return;
            };
            let _ = conn.write_all(buf).await;
        })
        .detach();
    }
}

#[cfg(compio_sim)]
async fn talk() {
    use compio::io::{AsyncReadExt, AsyncWrite, AsyncWriteExt};

    sleep(Duration::from_millis(10)).await;
    for _ in 0..3 {
        let mut conn = compio::net::TcpStream::connect("server:80").await.unwrap();
        conn.write_all(b"ping").await.unwrap();
        conn.shutdown().await.unwrap();
        let (_, reply) = conn.read_to_end(Vec::new()).await.unwrap();
        assert_eq!(reply, b"ping");
        sleep(Duration::from_millis(compio_sim::rand::below(300))).await;
    }
}

/// The trace and end time of seed `seed`, run with the determinism check's
/// tracing, in one go (`slices` empty) or by steps of the given sizes in
/// turn.
fn trace_of(seed: u64, slices: &[Duration]) -> (Trace, Duration) {
    let slices = slices.to_vec();
    on_fresh_thread(move || {
        let mut sim = Builder::new()
            .seed(seed)
            .check_determinism(true)
            .build()
            .unwrap();
        cluster(&mut sim);
        if slices.is_empty() {
            sim.run().unwrap();
        } else {
            let mut steps = 0;
            while !sim.step(slices[steps % slices.len()]).unwrap() {
                steps += 1;
                assert!(steps < 100_000, "the clients never finish");
            }
        }
        (sim.trace(), sim.elapsed())
    })
}

/// A seed stepped to its end, by small, large and uneven steps, has the
/// trace of the same seed run in one go.
#[test]
fn stepping_gives_the_trace_of_one_run() {
    let ms = Duration::from_millis;
    let ways: [&[Duration]; 4] = [
        &[ms(1)],
        &[ms(250)],
        &[Duration::from_secs(60)],
        &[ms(3), Duration::ZERO, ms(77), ms(1)],
    ];
    for seed in 0..6 {
        let (whole, end) = trace_of(seed, &[]);
        for slices in ways {
            let (stepped, stepped_end) = trace_of(seed, slices);
            assert_eq!(
                whole.first_divergence(&stepped),
                None,
                "seed {seed} stepped by {slices:?} diverged"
            );
            assert_eq!(whole.digest(), stepped.digest(), "seed {seed}, {slices:?}");
            assert_eq!(end, stepped_end, "seed {seed}, {slices:?}");
        }
    }
}

/// A test can check the state of the simulation between steps; the clock
/// stops at each step's end.
#[test]
fn state_can_be_checked_between_steps() {
    let ticks = Rc::new(Cell::new(0u32));
    let mut sim = Sim::new();
    let counter = ticks.clone();
    sim.client("ticker", async move {
        for _ in 0..10 {
            sleep(Duration::from_secs(1)).await;
            counter.set(counter.get() + 1);
        }
    });
    let mut seen = Vec::new();
    while !sim.step(Duration::from_millis(2500)).unwrap() {
        seen.push((sim.elapsed(), ticks.get()));
    }
    let at = |ms| Duration::from_millis(ms);
    assert_eq!(
        seen,
        [(at(2500), 2), (at(5000), 5), (at(7500), 7)],
        "the state after each step"
    );
    assert_eq!(ticks.get(), 10);
    // The last step ends when the client does, not at its deadline.
    assert_eq!(sim.elapsed(), Duration::from_secs(10));
    // With no client left, a step returns at once.
    assert!(sim.step(Duration::from_secs(5)).unwrap());
    assert_eq!(sim.elapsed(), Duration::from_secs(10));
}

/// A step reports a deadlock, as `run` does, and the time limit.
#[test]
fn a_step_reports_deadlocks_and_the_time_limit() {
    let mut sim = Builder::new().io_grace(Duration::ZERO).build().unwrap();
    sim.client("stuck", std::future::pending());
    assert!(matches!(
        sim.step(Duration::from_secs(1)),
        Err(Error::Deadlock { .. })
    ));

    let mut sim = Builder::new()
        .time_limit(Duration::from_secs(10))
        .build()
        .unwrap();
    sim.client("sleeper", async { sleep(Duration::from_secs(60)).await });
    assert!(!sim.step(Duration::from_secs(4)).unwrap());
    assert!(!sim.step(Duration::from_secs(4)).unwrap());
    // The clock stops at the limit.
    assert!(!sim.step(Duration::from_secs(4)).unwrap());
    assert_eq!(sim.elapsed(), Duration::from_secs(10));
    assert!(matches!(
        sim.step(Duration::from_secs(60)),
        Err(Error::TimeLimit { .. })
    ));
}
