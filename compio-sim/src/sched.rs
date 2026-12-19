//! The order in which runnable tasks are polled.

use compio::runtime::{Runnable, Scheduler, SchedulerFactory, TaskKey};

use crate::{Stream, context, context::Active};

/// How a simulation picks the next task to poll among the runnable ones.
///
/// Set it with [`Builder::scheduling`](crate::Builder::scheduling).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum Scheduling {
    /// compio's own first-in, first-out order. Every seed polls tasks in the
    /// same order, which helps when debugging a failure that does not depend
    /// on the interleaving.
    Fifo,
    /// A runnable task chosen uniformly at random, drawn from the seed. Each
    /// seed explores a different interleaving, and replays it exactly.
    #[default]
    Random,
}

impl Scheduling {
    /// The compio scheduler for this strategy, or `None` for compio's default.
    pub(crate) fn factory(self) -> Option<SchedulerFactory> {
        match self {
            Self::Fifo => None,
            Self::Random => Some(SchedulerFactory::new(|| Box::new(RandomOrder::default()))),
        }
    }
}

/// Polls a uniformly random runnable task.
#[derive(Debug, Default)]
struct RandomOrder {
    runnable: Vec<TaskKey>,
}

impl Scheduler for RandomOrder {
    fn schedule(&mut self, task: Runnable) {
        self.runnable.push(task.key);
    }

    fn next(&mut self) -> Option<TaskKey> {
        let index = match self.runnable.len() {
            0 => return None,
            // No choice to make, so no draw: a run without concurrency keeps
            // the same draws as under FIFO.
            1 => 0,
            n => context::with(|shared| shared.below(Stream::Sched, n as u64)) as usize,
        };
        Some(self.runnable.swap_remove(index))
    }

    fn remove(&mut self, key: TaskKey) {
        if let Some(index) = self.runnable.iter().position(|&k| k == key) {
            self.runnable.swap_remove(index);
        }
    }
}

/// Chooses which of several runtimes with tasks queued the run loop ticks
/// next.
#[derive(Debug)]
pub(crate) struct RuntimePicker {
    scheduling: Scheduling,
    // The runtime ticked last, for turns under `Fifo`.
    last: usize,
}

impl RuntimePicker {
    pub(crate) fn new(scheduling: Scheduling) -> Self {
        Self {
            scheduling,
            last: 0,
        }
    }

    /// `ready` holds the index and key of every runtime with tasks queued, in
    /// run-loop order, at least one. Returns the index to tick.
    pub(crate) fn pick(&mut self, ready: &[(usize, Active)]) -> usize {
        let index = match ready.len() {
            1 => ready[0].0,
            n => match self.scheduling {
                Scheduling::Random => {
                    ready[context::with(|shared| shared.below(Stream::Sched, n as u64)) as usize].0
                }
                Scheduling::Fifo => ready
                    .iter()
                    .map(|&(i, _)| i)
                    .find(|&i| i > self.last)
                    .unwrap_or(ready[0].0),
            },
        };
        self.last = index;
        index
    }
}
