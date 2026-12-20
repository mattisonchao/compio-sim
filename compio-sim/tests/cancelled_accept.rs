//! A cancelled accept that still takes a connection, with `--cfg
//! compio_sim`: the `cancelled_accept_lands` fault.
#![cfg(all(compio_sim, target_os = "linux"))]

use std::cell::{Cell, RefCell};
use std::future::{Future, poll_fn};
use std::pin::pin;
use std::rc::Rc;
use std::task::{Poll, Waker};
use std::time::Duration;

use compio::BufResult;
use compio::io::{AsyncRead, AsyncWriteExt};
use compio::net::{TcpListener, TcpStream};
use compio::time::{sleep, timeout};
use compio_sim::{Builder, Sim, net, process, runner};

/// A one-shot shutdown signal shared by the tasks of one simulation.
#[derive(Default)]
struct Signal {
    fired: Cell<bool>,
    waiter: RefCell<Option<Waker>>,
}

impl Signal {
    fn fire(&self) {
        self.fired.set(true);
        if let Some(waker) = self.waiter.borrow_mut().take() {
            waker.wake();
        }
    }

    async fn wait(&self) {
        poll_fn(|cx| {
            if self.fired.get() {
                Poll::Ready(())
            } else {
                *self.waiter.borrow_mut() = Some(cx.waker().clone());
                Poll::Pending
            }
        })
        .await;
    }
}

/// How a client of [`race`] ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Outcome {
    /// Accepted and answered.
    Served,
    /// Closed or reset without an answer.
    Closed,
    /// Neither, a second after the server stopped accepting.
    Hung,
}

/// A server that accepts until a shutdown signal, then drops its waiting
/// accept and keeps its listener open. A client connects and fires the
/// signal at once, so the shutdown races the connection's arrival in the
/// server's accept.
async fn race() -> Outcome {
    let stop = Rc::new(Signal::default());
    let s = stop.clone();
    process::spawn("server", move || {
        let stop = s.clone();
        async move {
            let listener = TcpListener::bind("0.0.0.0:80").await.unwrap();
            loop {
                let mut accept = pin!(listener.accept());
                let mut stopped = pin!(stop.wait());
                let accepted = poll_fn(|cx| {
                    if let Poll::Ready(accepted) = accept.as_mut().poll(cx) {
                        return Poll::Ready(Some(accepted));
                    }
                    stopped.as_mut().poll(cx).map(|()| None)
                })
                .await;
                let Some(accepted) = accepted else {
                    break;
                };
                let (mut conn, _) = accepted.unwrap();
                compio::runtime::spawn(async move {
                    conn.write_all(b"hello".to_vec()).await.0.unwrap();
                    std::future::pending::<()>().await;
                })
                .detach();
            }
            // Shut down: no more accepts, but the listener stays open.
            std::future::pending::<()>().await;
            drop(listener);
        }
    });
    // The client is a process of its own, spawned after the server, so the
    // connection reaches the listener's queue in the client's turn: the
    // client fires the shutdown before the server's accept runs again.
    let outcome = Rc::new(Cell::new(None));
    let o = outcome.clone();
    process::spawn("client", move || {
        let (stop, outcome) = (stop.clone(), o.clone());
        async move {
            sleep(Duration::from_millis(10)).await;
            let mut client = TcpStream::connect("server:80").await.unwrap();
            stop.fire();
            let read = timeout(Duration::from_secs(1), async {
                let BufResult(n, _) = client.read(Vec::with_capacity(8)).await;
                n
            })
            .await;
            outcome.set(Some(match read {
                Ok(Ok(n)) if n > 0 => Outcome::Served,
                Ok(_) => Outcome::Closed,
                Err(_) => Outcome::Hung,
            }));
        }
    });
    sleep(Duration::from_secs(2)).await;
    outcome.get().expect("the client finished")
}

/// A builder for seed `seed` with packets that arrive at once, so that the
/// client's connect returns, and fires the shutdown, at the instant its
/// connection is queued.
fn builder(seed: u64) -> Builder {
    let mut builder = Builder::new();
    builder
        .seed(seed)
        .net_latency(Duration::ZERO, Duration::ZERO);
    builder
}

/// Runs [`race`] with seed `seed` and the fault at `p`, set on the builder,
/// or at run time with `at_run_time`.
fn race_with(seed: u64, p: f64, at_run_time: bool) -> Outcome {
    let mut builder = builder(seed);
    if !at_run_time {
        builder.cancelled_accept_lands(p);
    }
    let mut sim: Sim = builder.build().unwrap();
    sim.block_on(async {
        if at_run_time {
            net::set_cancelled_accept_lands(p);
        }
        race().await
    })
    .unwrap()
}

/// The outcomes of seeds 0 to 63.
fn sweep(p: f64, at_run_time: bool) -> Vec<Outcome> {
    (0..64)
        .map(|seed| race_with(seed, p, at_run_time))
        .collect()
}

#[test]
fn without_the_fault_a_client_can_hang_in_the_queue() {
    let off = sweep(0.0, false);
    assert!(off.contains(&Outcome::Hung), "{off:?}");
    assert!(!off.contains(&Outcome::Closed), "{off:?}");
}

#[test]
fn with_the_fault_a_client_is_served_or_closed_and_never_hangs() {
    let on = sweep(1.0, false);
    assert!(!on.contains(&Outcome::Hung), "{on:?}");
    assert!(on.contains(&Outcome::Closed), "{on:?}");
    // The fault changes nothing for a client the server had accepted.
    let off = sweep(0.0, false);
    for (seed, (on, off)) in on.iter().zip(&off).enumerate() {
        if *off == Outcome::Served {
            assert_eq!(*on, Outcome::Served, "seed {seed}");
        }
    }
}

#[test]
fn set_cancelled_accept_lands_works_at_run_time() {
    assert_eq!(sweep(1.0, true), sweep(1.0, false));
}

#[test]
fn off_by_default_and_after_heal_all_the_fault_draws_nothing() {
    for seed in 0..8 {
        let digest = |set: bool| {
            let mut sim = builder(seed).build().unwrap();
            let outcome = sim
                .block_on(async {
                    if set {
                        net::set_cancelled_accept_lands(1.0);
                        net::heal_all();
                    }
                    race().await
                })
                .unwrap();
            (outcome, sim.trace().digest())
        };
        assert_eq!(digest(true), digest(false), "seed {seed}");
    }
}

/// The race over the runner's seeds, each replayed under the determinism
/// check: with the fault on, the client never hangs.
#[test]
fn the_race_replays() {
    runner::Config::from_env().run_test("cancelled_accept_race", &Race);
}

struct Race;

impl runner::Test for Race {
    fn configure(&self, builder: &mut Builder) {
        builder
            .net_latency(Duration::ZERO, Duration::ZERO)
            .cancelled_accept_lands(1.0);
    }

    fn run(&self, sim: &mut Sim) -> Result<(), compio_sim::Error> {
        sim.block_on(async {
            let outcome = race().await;
            assert_ne!(outcome, Outcome::Hung);
        })
    }
}
