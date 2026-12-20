//! Running a test body on one backend.

use std::future::Future;

use compio::driver::{DriverType, ProactorBuilder};
use compio::runtime::RuntimeBuilder;

/// A backend the suite runs against.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Backend {
    /// The io_uring driver.
    IoUring,
    /// The readiness-based `polling` driver.
    Polling,
    /// Whichever driver compio was built with, when this crate selects none
    /// itself (another crate in the build chose compio's driver feature).
    Compiled,
}

impl Backend {
    fn driver_type(self) -> Option<DriverType> {
        match self {
            Backend::IoUring => Some(DriverType::IoUring),
            Backend::Polling => Some(DriverType::Poll),
            Backend::Compiled => None,
        }
    }
}

/// Runs `f` to completion on a fresh runtime using `backend`.
///
/// # Panics
///
/// Panics if the runtime can't be built, or if it does not use the requested
/// driver, so a backend can't silently fall back to another one.
pub fn run<F, Fut>(backend: Backend, f: F) -> Fut::Output
where
    F: FnOnce() -> Fut,
    Fut: Future,
{
    let mut proactor = ProactorBuilder::new();
    if let Some(t) = backend.driver_type() {
        proactor.driver_type(t);
    }
    let runtime = RuntimeBuilder::new()
        .with_proactor(proactor)
        .build()
        .expect("build runtime");
    if let Some(t) = backend.driver_type() {
        assert_eq!(
            runtime.driver_type(),
            t,
            "runtime did not select the requested driver"
        );
    }
    runtime.block_on(f())
}

/// Runs `f` to completion in a simulation, on compio's simulated backend
/// (`--cfg compio_sim`).
///
/// # Panics
///
/// Panics if the simulation can't be built or doesn't finish.
#[cfg(compio_sim)]
pub fn run_sim<F, Fut>(f: F) -> Fut::Output
where
    F: FnOnce() -> Fut,
    Fut: Future,
{
    let mut sim = compio_sim::Builder::new()
        .build()
        .expect("build simulation");
    sim.block_on(f()).expect("simulation finishes")
}
