//! Where an event came from: the runtime, task or loop that made it.

use std::fmt;
use std::panic::Location;

use crate::process::Process;

/// A runtime as reports name it.
pub(crate) struct RuntimeName(pub(crate) Option<Process>, pub(crate) usize);

impl fmt::Display for RuntimeName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.0 {
            Some(process) => write!(f, "process {}, core {}", process.id(), self.1),
            None => f.write_str("the root runtime"),
        }
    }
}

/// A task key as reports show it: the executor's slot, and the generation
/// of the slot when it was reused.
pub(crate) struct TaskName(pub(crate) u64);

impl fmt::Display for TaskName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // compio's keys hold the slot in the low half and a version, odd
        // while the slot is in use, in the high half.
        let (slot, version) = (self.0 & 0xffff_ffff, self.0 >> 32);
        if version <= 1 {
            write!(f, "{slot}")
        } else {
            write!(f, "{slot}#{}", version / 2 + 1)
        }
    }
}

/// What was running when an event was recorded.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum Actor {
    /// The run loop itself: timers firing, I/O completing, the choice of
    /// runtime.
    #[default]
    RunLoop,
    /// The future given to `Sim::block_on`.
    Root,
    /// A task, while it was polled, and where it was spawned if known.
    Task {
        process: Option<Process>,
        core: usize,
        task: u64,
        spawned: Option<&'static Location<'static>>,
    },
}

/// `, spawned at <site>` when `site` is known, else nothing.
struct SpawnedAt(Option<&'static Location<'static>>);

impl fmt::Display for SpawnedAt {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.0 {
            Some(site) => write!(f, ", spawned at {site}"),
            None => Ok(()),
        }
    }
}

impl fmt::Display for Actor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::RunLoop => f.write_str("the run loop"),
            Self::Root => f.write_str("the future passed to block_on"),
            Self::Task {
                process,
                core,
                task,
                spawned,
            } => write!(
                f,
                "task {} on {}{}",
                TaskName(*task),
                RuntimeName(*process, *core),
                SpawnedAt(*spawned)
            ),
        }
    }
}

/// Where an event came from: what was running, and the call site that
/// made it, where known. For a wake or a poll, also where the task woken
/// or polled was spawned.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Origin {
    pub(crate) actor: Actor,
    pub(crate) site: Option<&'static Location<'static>>,
    pub(crate) spawned: Option<&'static Location<'static>>,
}

impl fmt::Display for Origin {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Some(site) = self.spawned {
            write!(f, "spawned at {site}, ")?;
        }
        write!(f, "in {}", self.actor)?;
        if let Some(site) = self.site {
            write!(f, ", at {site}")?;
        }
        Ok(())
    }
}
