//! A process's cores: spawning on one, and which one a task runs on.

use std::future::Future;
use std::panic::Location;

use compio::runtime::{JoinHandle, Runtime};

use crate::context;

use super::Process;
use super::current;

/// Spawns `future` on core `core` of the calling task's process, as part of
/// the same incarnation.
///
/// # Panics
///
/// Panics outside a process, if the process has no core `core`, or if that
/// core is stopped. [`try_spawn_on_core`] returns an error instead.
#[track_caller]
pub fn spawn_on_core<F: Future + 'static>(core: usize, future: F) -> JoinHandle<F::Output> {
    match try_spawn_on_core(core, future) {
        Ok(handle) => handle,
        Err(e) => panic!("compio-sim: spawn_on_core: {e}"),
    }
}

/// Spawns `future` on core `core` of the calling task's process, as part of
/// the same incarnation, or returns why it cannot.
///
/// # Errors
///
/// Returns [`SpawnError::NoSuchCore`] if the process has no core `core`, and
/// [`SpawnError::Stopped`] if [`Process::stop_core`] stopped it.
///
/// # Panics
///
/// Panics outside a process.
#[track_caller]
pub fn try_spawn_on_core<F: Future + 'static>(
    core: usize,
    future: F,
) -> Result<JoinHandle<F::Output>, SpawnError> {
    // Taken here: `#[track_caller]` does not reach into the closures below.
    let site = Location::caller();
    let process = current().expect("compio-sim: spawn_on_core outside a process");
    let tag = Runtime::with_current(|rt| rt.current_tag());
    context::with(|shared| {
        let runtime = {
            let cluster = shared.cluster.borrow();
            let state = cluster.process(process);
            if core >= state.runtimes.len() {
                return Err(SpawnError::NoSuchCore {
                    core,
                    cores: state.runtimes.len(),
                });
            }
            if state.stopped_cores.contains(&core) {
                return Err(SpawnError::Stopped { core });
            }
            state.runtimes[core].clone()
        };
        Ok(shared.as_active(Some((process, core)), || {
            runtime.enter(|| {
                runtime.with_tag(tag, || {
                    shared.spawning_at(site, || compio::runtime::spawn(future))
                })
            })
        }))
    })
}

/// Why [`try_spawn_on_core`] could not spawn.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
#[must_use]
pub enum SpawnError {
    /// The process has fewer cores.
    #[error("the process has {cores} cores, so no core {core}")]
    NoSuchCore {
        /// The core asked for.
        core: usize,
        /// How many cores the process has.
        cores: usize,
    },
    /// The core was stopped with [`Process::stop_core`].
    #[error("core {core} is stopped")]
    Stopped {
        /// The core asked for.
        core: usize,
    },
}

/// Panics unless a process with `cores` cores has core `core`.
pub(super) fn check_core(process: Process, cores: usize, core: usize) {
    assert!(
        core < cores,
        "compio-sim: process {} has {cores} cores, so no core {core}",
        process.0
    );
}

/// The core the calling task runs on, or `None` outside any process.
#[must_use]
pub fn core_index() -> Option<usize> {
    current()?;
    context::with(|shared| shared.active_core())
}
