//! Named points where a test can pause the code under test.

use std::io;

/// A named point where a test can pause the code under test.
///
/// In a simulation (with `--cfg compio_sim`) where the test registered a
/// barrier of this name with compio-sim's `barrier::Barrier`, the task
/// that reaches it waits until the test resumes it, and gets the error the
/// test fails it with, if any. Otherwise, and always outside a simulation,
/// it returns `Ok(())` at once: it draws nothing, wakes nothing and records
/// nothing, so adding one leaves every seed's run unchanged.
///
/// ```
/// use std::io;
///
/// async fn append(log: &mut Vec<u8>, entry: &[u8]) -> io::Result<()> {
///     log.extend_from_slice(entry);
///     // A test can stop here, after the append and before the ack.
///     compio_sim_buggify::barrier("after-append").await?;
///     Ok(())
/// }
/// # let mut log = Vec::new();
/// # let done = std::pin::pin!(append(&mut log, b"x"));
/// # let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
/// # assert!(matches!(
/// #     std::future::Future::poll(done, &mut cx),
/// #     std::task::Poll::Ready(Ok(()))
/// # ));
/// ```
///
/// # Errors
///
/// Returns the error the test resumed the task with.
pub async fn barrier(name: &str) -> io::Result<()> {
    #[cfg(compio_sim)]
    if let Some(paused) = crate::hook::barrier(name) {
        return paused.await;
    }
    #[cfg(not(compio_sim))]
    let _ = name;
    Ok(())
}
