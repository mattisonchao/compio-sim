//! Op-level conformance suite for compio.
//!
//! Every test pins one observable semantic of a compio operation (a result, a
//! byte count or an [`std::io::ErrorKind`]) and runs once per backend. The
//! same tests are meant to run against a simulated backend later, which must
//! give the same results as the real kernel.

use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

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

/// A uniquely named scratch directory, removed on drop.
pub struct Scratch {
    path: PathBuf,
}

impl Scratch {
    /// Creates a new empty scratch directory.
    ///
    /// # Panics
    ///
    /// Panics if the directory can't be created.
    pub fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let path =
            std::env::temp_dir().join(format!("compio-conformance-{}-{n}", std::process::id()));
        #[cfg(compio_sim)]
        compio_sim::fs::create_dir_all(&path).expect("create scratch dir");
        #[cfg(not(compio_sim))]
        {
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir(&path).expect("create scratch dir");
        }
        Self { path }
    }

    /// The directory path.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// A path inside the directory.
    #[must_use]
    pub fn join(&self, name: &str) -> PathBuf {
        self.path.join(name)
    }
}

impl Default for Scratch {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        // A simulated directory disappears with its simulation.
        #[cfg(not(compio_sim))]
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

/// Defines conformance tests, each run once per backend.
///
/// ```ignore
/// conformance! {
///     /// Pins: what this test pins.
///     async fn name() { /* body */ }
/// }
/// ```
///
/// expands to a module `name` with one `#[test]` per driver this crate enables:
/// `io-uring` (Linux only, as compio has no io_uring elsewhere) and `polling`.
/// When neither applies, a single `compiled` test runs on the driver compio was
/// built with.
#[macro_export]
macro_rules! conformance {
    ($( $(#[$meta:meta])* async fn $name:ident() $body:block )*) => {$(
        $(#[$meta])*
        mod $name {
            #[allow(unused_imports)]
            use super::*;

            async fn body() $body

            #[cfg(compio_sim)]
            #[test]
            fn sim() {
                $crate::run_sim(body)
            }

            #[cfg(all(not(compio_sim), target_os = "linux", feature = "io-uring"))]
            #[test]
            fn io_uring() {
                $crate::run($crate::Backend::IoUring, body)
            }

            #[cfg(all(not(compio_sim), feature = "polling"))]
            #[test]
            fn polling() {
                $crate::run($crate::Backend::Polling, body)
            }

            #[cfg(not(any(
                compio_sim,
                all(target_os = "linux", feature = "io-uring"),
                feature = "polling",
            )))]
            #[test]
            fn compiled() {
                $crate::run($crate::Backend::Compiled, body)
            }
        }
    )*};
}
