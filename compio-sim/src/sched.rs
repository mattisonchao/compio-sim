//! The order in which runnable tasks are polled.

use std::collections::BTreeMap;
use std::panic::Location;

use compio::runtime::{Runnable, Runtime, Scheduler, SchedulerFactory, TaskKey};

use crate::context::Active;
use crate::process::Process;
use crate::trace::Actor;
use crate::{Event, Stream, context};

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
    /// Probabilistic concurrency testing: every task (and runtime) gets a
    /// random priority, the highest-priority runnable one always goes next,
    /// and at `depth - 1` points drawn over the first `steps` steps the one
    /// about to run drops below all others.
    ///
    /// A bug that needs `depth` ordering constraints to show up is found by a
    /// single seed with probability at least `1 / (n * steps^(depth - 1))`
    /// for `n` tasks, far better than uniform random choice for small
    /// depths. Set `steps` near the number of polls a run takes. Each runtime
    /// applies it to its own tasks, and the run loop to the choice of
    /// runtime.
    Pct {
        /// The bug depth to aim for, at least 1. Depth 1 runs tasks in a
        /// random fixed priority order.
        depth: u32,
        /// The number of steps over which the priority changes are spread,
        /// at least 1.
        steps: u64,
    },
}

impl Scheduling {
    /// The compio scheduler for this strategy, or `None` for compio's default.
    /// With `traced`, the runtime it names records every wake and poll in
    /// the trace (the determinism check).
    pub(crate) fn factory(self, traced: Option<Active>) -> Option<SchedulerFactory> {
        let tracer = traced.map(Tracer::new);
        match self {
            Self::Fifo => None,
            Self::Random => Some(SchedulerFactory::new(move || {
                Box::new(RandomOrder {
                    runnable: Queue::default(),
                    tracer,
                    spawns: Spawns::default(),
                })
            })),
            Self::Pct { depth, steps } => {
                let pct = Pct::new(depth, steps);
                Some(SchedulerFactory::new(move || {
                    Box::new(PctOrder {
                        runnable: Vec::new(),
                        pct: pct.clone(),
                        tracer,
                        spawns: Spawns::default(),
                    })
                }))
            }
        }
    }
}

/// Records a runtime's wakes and polls in the trace, and which task runs.
#[derive(Debug, Clone, Copy)]
struct Tracer {
    process: Option<Process>,
    core: usize,
}

impl Tracer {
    fn new(runtime: Active) -> Self {
        let (process, core) = runtime.map_or((None, 0), |(process, core)| (Some(process), core));
        Self { process, core }
    }

    /// Records the wake of `task`, spawned at `spawned` if known.
    fn wake(self, task: TaskKey, spawned: Option<&'static Location<'static>>) {
        let (process, core, task) = (self.process, self.core, task.as_u64());
        context::try_with(|shared| {
            shared.record_task(
                Event::Wake {
                    process,
                    core,
                    task,
                },
                spawned,
            );
        });
    }

    /// The scheduler is about to choose: what it draws, and the poll it
    /// records, belong to the run loop, not to the task polled last.
    fn choosing(self) {
        context::try_with(|shared| shared.set_actor(Actor::RunLoop));
    }

    /// Records the poll of `task`, spawned at `spawned` if known, and makes
    /// it the actor of the events that follow.
    fn poll(self, task: TaskKey, spawned: Option<&'static Location<'static>>) {
        let (process, core, task) = (self.process, self.core, task.as_u64());
        context::try_with(|shared| {
            shared.record_task(
                Event::Poll {
                    process,
                    core,
                    task,
                },
                spawned,
            );
            shared.set_actor(Actor::Task {
                process,
                core,
                task,
                spawned,
            });
        });
    }
}

/// Where each live task of a runtime was spawned, for the divergence report.
///
/// Kept only for a traced runtime, and only read when recording a wake or a
/// poll: it never changes which task runs next, and the trace's equality and
/// digest leave it out. A task's entry goes when it leaves the executor.
#[derive(Debug, Default)]
struct Spawns(BTreeMap<TaskKey, &'static Location<'static>>);

impl Spawns {
    /// The task `key` was spawned at `location`, or at the site compio-sim
    /// spawned it for (`Shared::spawning_at`).
    #[cfg(compio_sim)]
    fn insert(
        &mut self,
        tracer: Option<Tracer>,
        key: TaskKey,
        location: Option<&'static Location<'static>>,
    ) {
        if tracer.is_none() {
            return;
        }
        let site = context::try_with(|shared| shared.spawn_site())
            .flatten()
            .or(location);
        if let Some(site) = site {
            self.0.insert(key, site);
        }
    }

    fn of(&self, key: TaskKey) -> Option<&'static Location<'static>> {
        self.0.get(&key).copied()
    }

    fn remove(&mut self, key: TaskKey) {
        self.0.remove(&key);
    }
}

/// The runnable tasks, in the order the draws index. While many are queued
/// it also keeps where each one is, so that taking one out by key (a task
/// that left while queued) walks nothing. The order is the same either way.
#[derive(Debug, Default)]
struct Queue {
    keys: Vec<TaskKey>,
    at: Option<BTreeMap<TaskKey, usize>>,
}

/// From this many queued tasks the queue keeps their places; below
/// [`PLACES_UNTIL`] it lets them go, as a short walk costs less.
const PLACES_FROM: usize = 1024;
const PLACES_UNTIL: usize = 256;

impl Queue {
    #[inline]
    fn len(&self) -> usize {
        self.keys.len()
    }

    /// Queue `key`, last. The executor never queues a task twice.
    #[inline]
    fn push(&mut self, key: TaskKey) {
        self.keys.push(key);
        if self.at.is_some() || self.keys.len() >= PLACES_FROM {
            self.place_last();
        }
    }

    /// Take out the task at `index`; the last one takes its place.
    #[inline]
    fn take(&mut self, index: usize) -> TaskKey {
        let key = self.keys.swap_remove(index);
        if self.at.is_some() {
            self.unplace(key, index);
        }
        key
    }

    /// Where `key` is, if it is queued.
    #[inline]
    fn find(&self, key: TaskKey) -> Option<usize> {
        match &self.at {
            Some(at) => at.get(&key).copied(),
            None => self.keys.iter().position(|&k| k == key),
        }
    }

    /// Record the place of the key just queued, or of every key once there
    /// are [`PLACES_FROM`].
    #[inline(never)]
    fn place_last(&mut self) {
        let last = self.keys.len() - 1;
        match &mut self.at {
            Some(at) => {
                let old = at.insert(self.keys[last], last);
                debug_assert!(old.is_none(), "a task is queued once");
            }
            None => {
                self.at = Some(self.keys.iter().enumerate().map(|(i, &k)| (k, i)).collect());
            }
        }
    }

    /// `key` left from `index`, which the last key took: forget its place
    /// and move that one's, or let every place go once few are queued.
    #[inline(never)]
    fn unplace(&mut self, key: TaskKey, index: usize) {
        if self.keys.len() < PLACES_UNTIL {
            self.at = None;
        } else if let Some(at) = &mut self.at {
            at.remove(&key);
            if let Some(&moved) = self.keys.get(index) {
                at.insert(moved, index);
            }
        }
    }
}

/// Polls a uniformly random runnable task.
#[derive(Debug)]
struct RandomOrder {
    runnable: Queue,
    tracer: Option<Tracer>,
    spawns: Spawns,
}

impl Scheduler for RandomOrder {
    fn schedule(&mut self, task: Runnable) {
        if let Some(tracer) = self.tracer {
            tracer.wake(task.key, self.spawns.of(task.key));
        }
        self.runnable.push(task.key);
    }

    fn next(&mut self) -> Option<TaskKey> {
        if let Some(tracer) = self.tracer {
            tracer.choosing();
        }
        let index = match self.runnable.len() {
            0 => return None,
            // No choice to make, so no draw: a run without concurrency keeps
            // the same draws as under FIFO.
            1 => 0,
            n => context::with(|shared| shared.below(Stream::Sched, n as u64)) as usize,
        };
        let key = self.runnable.take(index);
        if let Some(tracer) = self.tracer {
            tracer.poll(key, self.spawns.of(key));
        }
        Some(key)
    }

    fn remove(&mut self, key: TaskKey) {
        if let Some(index) = self.runnable.find(key) {
            self.runnable.take(index);
        }
        self.spawns.remove(key);
    }

    #[cfg(compio_sim)]
    fn spawned(&mut self, key: TaskKey, location: Option<&'static Location<'static>>) {
        self.spawns.insert(self.tracer, key, location);
    }
}

/// Polls the runnable task of highest PCT priority.
#[derive(Debug)]
struct PctOrder {
    runnable: Vec<TaskKey>,
    pct: Pct<TaskKey>,
    tracer: Option<Tracer>,
    spawns: Spawns,
}

impl Scheduler for PctOrder {
    fn schedule(&mut self, task: Runnable) {
        if let Some(tracer) = self.tracer {
            tracer.wake(task.key, self.spawns.of(task.key));
        }
        self.runnable.push(task.key);
    }

    fn next(&mut self) -> Option<TaskKey> {
        if self.runnable.is_empty() {
            return None;
        }
        if let Some(tracer) = self.tracer {
            tracer.choosing();
        }
        let key = self.pct.pick(&self.runnable);
        self.runnable.retain(|&k| k != key);
        if let Some(tracer) = self.tracer {
            tracer.poll(key, self.spawns.of(key));
        }
        Some(key)
    }

    fn remove(&mut self, key: TaskKey) {
        self.runnable.retain(|&k| k != key);
        self.pct.forget(&key);
        self.spawns.remove(key);
    }

    #[cfg(compio_sim)]
    fn spawned(&mut self, key: TaskKey, location: Option<&'static Location<'static>>) {
        self.spawns.insert(self.tracer, key, location);
    }
}

/// The PCT priorities of one level: the tasks of a runtime, or the runtimes
/// of the run loop.
#[derive(Debug, Clone)]
pub(crate) struct Pct<K> {
    depth: u32,
    steps: u64,
    step: u64,
    // The steps at which the chosen one drops, in order; drawn at the first
    // pick, which runs inside the simulation.
    points: Option<Vec<u64>>,
    drops: u32,
    priorities: BTreeMap<K, u64>,
}

impl<K: Ord + Copy> Pct<K> {
    pub(crate) fn new(depth: u32, steps: u64) -> Self {
        assert!(depth >= 1, "compio-sim: PCT needs a depth of at least 1");
        assert!(steps >= 1, "compio-sim: PCT needs at least 1 step");
        Self {
            depth,
            steps,
            step: 0,
            points: None,
            drops: 0,
            priorities: BTreeMap::new(),
        }
    }

    /// The one of `ready` (not empty) to run now.
    pub(crate) fn pick(&mut self, ready: &[K]) -> K {
        let draw = || context::with(|shared| shared.draw(Stream::Sched));
        let (depth, steps) = (self.depth, self.steps);
        let points = self.points.get_or_insert_with(|| {
            let mut points: Vec<u64> = (1..depth)
                .map(|_| 1 + context::with(|shared| shared.below(Stream::Sched, steps)))
                .collect();
            points.sort_unstable();
            points
        });
        self.step += 1;
        for &k in ready {
            // Initial priorities are all above the ones a drop assigns.
            self.priorities
                .entry(k)
                .or_insert_with(|| u64::from(depth) + (draw() >> 1));
        }
        let chosen = *ready
            .iter()
            .max_by_key(|k| (self.priorities[*k], **k))
            .expect("pick needs a ready one");
        while points.get(self.drops as usize) == Some(&self.step) {
            self.drops += 1;
            // Each drop goes below the ones before it.
            self.priorities
                .insert(chosen, u64::from(depth - self.drops));
        }
        chosen
    }

    /// `key` is gone for good.
    pub(crate) fn forget(&mut self, key: &K) {
        self.priorities.remove(key);
    }
}

/// Chooses which of several runtimes with tasks queued the run loop ticks
/// next.
#[derive(Debug)]
pub(crate) struct RuntimePicker {
    scheduling: Scheduling,
    pct: Option<Pct<Active>>,
    // The runtime ticked last, for turns under `Fifo`.
    last: usize,
    // The runtimes with tasks queued, kept between picks for its capacity.
    ready: Vec<usize>,
}

impl RuntimePicker {
    pub(crate) fn new(scheduling: Scheduling) -> Self {
        Self {
            scheduling,
            last: 0,
            ready: Vec::new(),
            pct: match scheduling {
                Scheduling::Pct { depth, steps } => Some(Pct::new(depth, steps)),
                _ => None,
            },
        }
    }

    /// Of `runtimes`, in run-loop order, picks the index of the one to tick
    /// among those with tasks queued, or `None` when none has any.
    pub(crate) fn pick_ready(&mut self, runtimes: &[(Active, Runtime)]) -> Option<usize> {
        // A simulation without processes has only its root runtime: there is
        // no choice to make, as in `pick` with one ready, so no list to build.
        if let [(_, root)] = runtimes {
            let ready = root.has_scheduled_tasks();
            if ready {
                self.last = 0;
            }
            return ready.then_some(0);
        }
        let mut ready = std::mem::take(&mut self.ready);
        ready.clear();
        ready.extend(
            runtimes
                .iter()
                .enumerate()
                .filter(|(_, (_, rt))| rt.has_scheduled_tasks())
                .map(|(i, _)| i),
        );
        let index = (!ready.is_empty()).then(|| self.pick(&ready, runtimes));
        self.ready = ready;
        index
    }

    /// `ready` holds the index in `runtimes` of every runtime with tasks
    /// queued, in run-loop order, at least one. Returns the index to tick.
    fn pick(&mut self, ready: &[usize], runtimes: &[(Active, Runtime)]) -> usize {
        let index = match ready.len() {
            1 => ready[0],
            n => match self.scheduling {
                Scheduling::Random => {
                    ready[context::with(|shared| shared.below(Stream::Sched, n as u64)) as usize]
                }
                Scheduling::Fifo => ready
                    .iter()
                    .copied()
                    .find(|&i| i > self.last)
                    .unwrap_or(ready[0]),
                Scheduling::Pct { .. } => {
                    let keys: Vec<_> = ready.iter().map(|&i| runtimes[i].0).collect();
                    let pct = self.pct.as_mut().expect("made for Pct");
                    let key = pct.pick(&keys);
                    ready[keys.iter().position(|k| *k == key).expect("picked")]
                }
            },
        };
        self.last = index;
        index
    }
}

/// The same pick, among runtimes kept in a set rather than listed.
#[cfg(compio_sim)]
mod among;
