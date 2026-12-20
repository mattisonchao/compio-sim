//! Tests of the getting-started example under compio-sim.

use std::cell::Cell;
use std::time::Duration;

use getting_started::retry;

fn jitter(_attempt: u32) -> Duration {
    Duration::from_millis(compio_sim::rand::below(100))
}

#[compio_sim::test]
async fn gives_up_after_the_last_attempt() {
    let calls = Cell::new(0);
    let result: Result<(), &str> = retry(5, Duration::from_secs(1), jitter, || async {
        calls.set(calls.get() + 1);
        Err("down")
    })
    .await;

    assert_eq!(result, Err("down"));
    assert_eq!(calls.get(), 5);
    // 1 + 2 + 4 + 8 seconds of backoff, plus up to 99 ms of jitter each.
    let waited = compio_sim::time::elapsed();
    assert!(waited >= Duration::from_secs(15), "{waited:?}");
    assert!(
        waited < Duration::from_secs(15) + Duration::from_millis(400),
        "{waited:?}"
    );
}

#[compio_sim::test]
async fn succeeds_once_the_service_is_back() {
    // The service comes back after a random outage of up to a minute.
    let outage = Duration::from_secs(compio_sim::rand::below(60));
    let result = retry(10, Duration::from_millis(500), jitter, || async {
        if compio_sim::time::elapsed() >= outage {
            Ok("up")
        } else {
            Err("down")
        }
    })
    .await;
    assert_eq!(result, Ok("up"));
}
