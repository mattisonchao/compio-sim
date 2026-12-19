//! The example of the getting-started skill: retry an operation with
//! exponential backoff and jitter.

use std::time::Duration;

/// Calls `op` until it succeeds or `attempts` calls have failed, sleeping
/// `base * 2^n` plus `jitter(n)` after the `n`th failure.
///
/// `jitter` is a parameter so that tests can draw it from the simulation and
/// production code from wherever it likes.
pub async fn retry<T, E, F, Fut>(
    attempts: u32,
    base: Duration,
    mut jitter: impl FnMut(u32) -> Duration,
    mut op: F,
) -> Result<T, E>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<T, E>>,
{
    let mut n = 0;
    loop {
        match op().await {
            Ok(value) => return Ok(value),
            Err(e) if n + 1 >= attempts => return Err(e),
            Err(_) => {
                compio::time::sleep(base * 2u32.pow(n) + jitter(n)).await;
                n += 1;
            }
        }
    }
}
