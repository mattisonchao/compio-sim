//! Running a closure on a thread of its own, as the runner runs each seed.

use std::panic::resume_unwind;
use std::thread;

/// Runs `f` on a new thread and returns what it returns; a panic of `f` is
/// resumed on this thread. The new thread carries this thread's name, so
/// test output still names the test.
///
/// Some state is made once per thread from the OS's random source: the
/// keys of `std`'s hash maps, and `rand`'s thread generator. A simulation
/// built on a fresh thread makes that state inside the simulation, from the
/// seed, so two runs of a seed iterate their hash maps in the same order.
/// The runner runs every seed this way; use this to build simulations by
/// hand the same way. See
/// [Hash maps and determinism](crate#hash-maps-and-determinism).
///
/// ```
/// let trace = |seed| {
///     compio_sim::on_fresh_thread(|| {
///         let mut sim = compio_sim::Builder::new().seed(seed).build().unwrap();
///         sim.block_on(async { compio_sim::rand::u64() }).unwrap();
///         sim.trace()
///     })
/// };
/// assert_eq!(trace(3).first_divergence(&trace(3)), None);
/// ```
///
/// # Panics
///
/// Resumes the panic of `f`, and panics if the thread cannot be started.
pub fn on_fresh_thread<T, F>(f: F) -> T
where
    F: FnOnce() -> T + Send,
    T: Send,
{
    match on_fresh_thread_caught(f) {
        Ok(value) => value,
        Err(payload) => resume_unwind(payload),
    }
}

/// Runs `f` on a new thread named like this one, and returns its result or
/// its panic.
pub(crate) fn on_fresh_thread_caught<T, F>(f: F) -> thread::Result<T>
where
    F: FnOnce() -> T + Send,
    T: Send,
{
    let mut builder = thread::Builder::new();
    if let Some(name) = thread::current().name() {
        builder = builder.name(name.to_owned());
    }
    thread::scope(|scope| {
        builder
            .spawn_scoped(scope, f)
            .expect("compio-sim: failed to start a fresh thread")
            .join()
    })
}
