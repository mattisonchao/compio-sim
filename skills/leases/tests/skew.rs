//! The lease lock under clock skew, link delays and partitions: no two
//! clients may hold it at once.
#![cfg(all(compio_sim, target_os = "linux"))]
#![allow(
    clippy::disallowed_methods,
    reason = "catches the failure the wall clock must cause"
)]

use std::cell::RefCell;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::rc::Rc;
use std::time::Duration;

use compio::time::{sleep, timeout};
use compio_sim::runner::Config;
use compio_sim::{machine, net, process, rand, time};
use leases::{Clock, acquire, serve};

/// Four clients take the lock in turn while the faults run. Fails if two
/// held it at the same moment.
async fn exclusive(clock: Clock) -> Result<(), String> {
    let dc = machine::add_datacenter();
    let server = machine::add("lock", dc);
    process::spawn_on(server, "lock", || async {
        serve("0.0.0.0:80").await.unwrap()
    });
    let held = Rc::new(RefCell::new(Vec::new()));
    for id in 0..4 {
        let held = held.clone();
        let client = machine::add(format!("client{id}"), dc);
        process::spawn_on(client, "client", move || {
            let held = held.clone();
            async move {
                for _ in 0..30 {
                    sleep(Duration::from_millis(rand::below(100))).await;
                    let attempt = timeout(Duration::from_millis(200), acquire("lock:80", clock));
                    let Ok(Ok(Some(lease))) = attempt.await else {
                        continue;
                    };
                    // Work while the lease has time left, checking often.
                    let enter = time::elapsed();
                    for _ in 0..rand::below(40) {
                        if lease.remaining() < Duration::from_millis(10) {
                            break;
                        }
                        sleep(Duration::from_millis(10)).await;
                    }
                    held.borrow_mut().push((enter, time::elapsed(), id));
                }
            }
        });
    }
    // Wall clocks stepped by up to 30 s either way, slow and cut links.
    for _ in 0..rand::below(60) {
        sleep(Duration::from_millis(rand::below(100))).await;
        let client = machine::by_name(&format!("client{}", rand::below(4))).unwrap();
        match rand::below(5) {
            0 => time::set_clock_skew(client, (rand::below(60_000) as i64 - 30_000) * 1_000_000),
            1 => net::add_latency(client, server, Duration::from_millis(rand::below(150))),
            2 => net::clog(client, server, Duration::from_millis(rand::below(500))),
            3 => net::partition(client, server),
            _ => net::heal_all(),
        }
    }
    sleep(Duration::from_secs(10)).await;
    let mut held = held.borrow().clone();
    held.sort();
    for pair in held.windows(2) {
        let ((_, left, a), (took, _, b)) = (pair[0], pair[1]);
        if left > took {
            return Err(format!(
                "client {a} held the lock until {left:?}, client {b} took it at {took:?}"
            ));
        }
    }
    Ok(())
}

#[compio_sim::test]
async fn a_monotonic_lease_stays_exclusive() -> Result<(), String> {
    exclusive(Clock::Monotonic).await
}

/// Timed with the wall clock, a lease outlives the server's when the clock
/// is stepped back while it runs: the sweep fails, and prints the seed.
#[test]
fn a_wall_clock_lease_overlaps_under_skew() {
    let failure = catch_unwind(AssertUnwindSafe(|| {
        Config::default()
            .seeds(0..64)
            .run("wall_clock_lease", || exclusive(Clock::Wall));
    }))
    .expect_err("a seed lets two clients hold the lock");
    let message = failure.downcast_ref::<String>().expect("a message");
    assert!(message.contains("held the lock until"), "{message}");
}
