//! [`Builder`], which configures and builds a [`Sim`].

use std::cell::{Cell, RefCell};
use std::io;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use compio::runtime::RuntimeBuilder;

use crate::clock::VirtualClock;
use crate::context::{DEFAULT_WALL_EPOCH, Shared};
use crate::escape::Escapes;
use crate::sched::RuntimePicker;
#[cfg(compio_sim)]
use crate::world::{self, World};
use crate::{Scheduling, context};

#[cfg(any(doc, all(compio_sim, target_os = "linux")))]
use super::Error;
use super::Sim;

#[cfg(compio_sim)]
mod network;

/// How long, in real time, an idle simulation waits for real I/O by default.
const DEFAULT_IO_GRACE: Duration = Duration::from_millis(100);

/// How many steps the run loop takes without virtual time moving, by default,
/// before it reports a livelock.
const DEFAULT_LIVELOCK_LIMIT: u64 = 5_000_000;

/// How much virtual time a simulation may take, by default, before it fails
/// with [`Error::TimeLimit`].
const DEFAULT_TIME_LIMIT: Duration = Duration::from_secs(3600);

/// Configures and builds a [`Sim`].
///
/// ```
/// use std::time::Duration;
///
/// let mut sim = compio_sim::Builder::new().seed(1).build().unwrap();
/// sim.block_on(async {
///     compio::time::sleep(Duration::from_secs(3600)).await;
///     assert_eq!(compio_sim::time::elapsed(), Duration::from_secs(3600));
/// })
/// .unwrap();
/// ```
#[derive(Debug, Clone)]
pub struct Builder {
    seed: u64,
    io_grace: Duration,
    time_limit: Option<Duration>,
    livelock_limit: Option<u64>,
    clock_spin: Option<crate::time::ClockSpin>,
    wall_clock: SystemTime,
    escapes: Escapes,
    // The settings of the simulated network and disks.
    #[cfg(compio_sim)]
    world: world::Config,
    scheduling: Scheduling,
    buggify: crate::buggify::Plan,
    check_determinism: bool,
    // Keep only the newest events of the trace; see `bounded_trace`.
    bounded_trace: bool,
    // Room to make in the trace before the run; see `reserve_trace`.
    reserve_trace: Option<(usize, usize)>,
}

impl Default for Builder {
    fn default() -> Self {
        Self::new()
    }
}

impl Builder {
    /// A builder with seed 0 and the default I/O grace period, time limit and
    /// livelock limit.
    #[must_use]
    pub fn new() -> Self {
        Self {
            seed: 0,
            io_grace: DEFAULT_IO_GRACE,
            time_limit: Some(DEFAULT_TIME_LIMIT),
            livelock_limit: Some(DEFAULT_LIVELOCK_LIMIT),
            clock_spin: Some(crate::time::ClockSpin::default()),
            wall_clock: SystemTime::UNIX_EPOCH + DEFAULT_WALL_EPOCH,
            escapes: Escapes::default(),
            #[cfg(compio_sim)]
            world: world::Config::default(),
            scheduling: Scheduling::Random,
            buggify: crate::buggify::Plan::default(),
            check_determinism: false,
            bounded_trace: false,
            reserve_trace: None,
        }
    }

    /// Sets the seed that every random choice of the simulation follows from.
    pub fn seed(&mut self, seed: u64) -> &mut Self {
        self.seed = seed;
        self
    }

    /// Sets how long, in real time, the simulation waits for real I/O when
    /// nothing can run and no timer is pending, before it reports a deadlock.
    ///
    /// The simulation does not intercept I/O yet: sockets, files and blocking
    /// tasks still go to the kernel and complete in real time. This grace
    /// period lets them finish. Zero reports a deadlock at once, which suits
    /// code that does no I/O. Defaults to 100 ms.
    ///
    /// With `--cfg compio_sim` sockets, files and blocking tasks are simulated
    /// and the grace period is not used.
    pub fn io_grace(&mut self, grace: Duration) -> &mut Self {
        self.io_grace = grace;
        self
    }

    /// Fails the simulation with [`Error::TimeLimit`] once virtual time would
    /// pass `limit`; `None` lets it run without limit. Defaults to an hour.
    ///
    /// It stops code that keeps a timer going forever, which never deadlocks
    /// but never finishes either. Raise it for a test that means to run for
    /// longer. Without a limit, a seed stuck in a timer loop runs forever.
    pub fn time_limit(&mut self, limit: impl Into<Option<Duration>>) -> &mut Self {
        self.time_limit = limit.into();
        self
    }

    /// Fails the simulation with [`Error::Livelock`] once it takes `steps`
    /// steps in a row without virtual time moving; `None` never does.
    /// Defaults to 5,000,000.
    ///
    /// A step polls the future given to [`Sim::block_on`] or a batch of
    /// runnable tasks. Tasks that keep waking each other without waiting for
    /// time or I/O never deadlock and never let time pass; this stops them.
    pub fn livelock_limit(&mut self, steps: impl Into<Option<u64>>) -> &mut Self {
        self.livelock_limit = steps.into();
        self
    }

    /// Sets how code that busy-waits on the clock is treated (`--cfg
    /// compio_sim` on Linux): after a [threshold](crate::time::ClockSpin) of
    /// clock reads in one scheduler step, each read moves virtual time a
    /// little, so a loop waiting for a moment passes it; past a limit the run
    /// fails with [`Error::Livelock`]. Defaults to
    /// [`ClockSpin::default`](crate::time::ClockSpin::default). `None`
    /// leaves the clock still within a step, so such a loop never ends.
    pub fn clock_spin(&mut self, spin: impl Into<Option<crate::time::ClockSpin>>) -> &mut Self {
        self.clock_spin = spin.into();
        self
    }

    /// Sets what the wall clock reads when the simulation starts. It then
    /// moves with virtual time. Defaults to 2025-01-01 00:00:00 UTC.
    ///
    /// With `--cfg compio_sim` on Linux, `std::time::SystemTime::now()` and
    /// other wall-clock reads inside the simulation follow it.
    pub fn wall_clock(&mut self, start: SystemTime) -> &mut Self {
        self.wall_clock = start;
        self
    }

    /// Sets what happens when code inside the simulation reaches the real
    /// machine around compio (`--cfg compio_sim` on Linux): by default the
    /// run fails. See [`escape`](crate::escape).
    pub fn escapes(&mut self, escapes: Escapes) -> &mut Self {
        self.escapes = escapes;
        self
    }

    /// Sets how runnable tasks are ordered. Defaults to
    /// [`Scheduling::Random`].
    pub fn scheduling(&mut self, scheduling: Scheduling) -> &mut Self {
        self.scheduling = scheduling;
        self
    }

    /// Forces the `buggify!` failpoint `name` to fire each time it is
    /// reached, from the start of the simulation, as
    /// [`buggify::force`](crate::buggify::force) does inside it.
    pub fn buggify_force(&mut self, name: &'static str) -> &mut Self {
        self.buggify_force_with(name, 1.0)
    }

    /// Forces the `buggify!` failpoint `name` to fire with probability `p`,
    /// from the start of the simulation, as
    /// [`buggify::force_with`](crate::buggify::force_with) does inside it.
    ///
    /// # Panics
    ///
    /// Panics if `p` is not between 0 and 1.
    pub fn buggify_force_with(&mut self, name: &'static str, p: f64) -> &mut Self {
        crate::buggify::check_probability(p);
        let planned = crate::buggify::Planned::Fire(p);
        self.buggify.forces.push((name, planned));
        self
    }

    /// Makes the `buggify!` failpoint `name` never fire, from the start of
    /// the simulation, as [`buggify::disable`](crate::buggify::disable) does
    /// inside it.
    pub fn buggify_disable(&mut self, name: &'static str) -> &mut Self {
        let planned = crate::buggify::Planned::Disable;
        self.buggify.forces.push((name, planned));
        self
    }

    /// Hands the `buggify!` failpoint `name` a value, from the start of the
    /// simulation, as [`buggify::force_value`](crate::buggify::force_value)
    /// does inside it. Each simulation built gets its own clone.
    pub fn buggify_force_value<T: Clone + Send + Sync + 'static>(
        &mut self,
        name: &'static str,
        value: T,
    ) -> &mut Self {
        let make = move || -> Rc<dyn std::any::Any> { Rc::new(value.clone()) };
        let planned = crate::buggify::Planned::Value(Arc::new(make));
        self.buggify.forces.push((name, planned));
        self
    }

    /// Removes the forces planned so far for the `buggify!` failpoint
    /// `name`, so that it starts the simulation as written; inside it,
    /// [`buggify::unforce`](crate::buggify::unforce) does the same.
    pub fn buggify_unforce(&mut self, name: &'static str) -> &mut Self {
        self.buggify.forces.retain(|(planned, _)| *planned != name);
        self
    }

    /// Sets whether the simulation may end with forced `buggify!` names that
    /// no site reached; see
    /// [`buggify::allow_unreached`](crate::buggify::allow_unreached).
    /// Defaults to `false`: such a name fails the run.
    pub fn buggify_allow_unreached(&mut self, allow: bool) -> &mut Self {
        self.buggify.allow_unreached = allow;
        self
    }

    /// Sets whether the simulation is one of several runs of a seed whose
    /// traces are compared, as the runner's
    /// [determinism check](crate::runner::Config::check_determinism) does.
    /// Off by default; the runner turns it on when it checks.
    ///
    /// The trace then also records each task wake and each poll
    /// ([`Event::Wake`](crate::Event::Wake), [`Event::Poll`](crate::Event::Poll),
    /// under [`Scheduling::Random`] and [`Scheduling::Pct`]), so a run that
    /// wakes tasks in another order differs at the first such wake, and
    /// keeps, for each event, the task that made it and the call site of
    /// [`rand`](crate::rand) draws, which
    /// [`Trace::divergence_report`](crate::Trace::divergence_report) prints.
    /// A trace recorded with the check therefore has more events, and
    /// another [digest](crate::Trace::digest), than one without it. Without
    /// the check none of this is recorded, and nothing is spent on it.
    ///
    /// With the check on, what is known to make two runs of a seed differ
    /// fails the run rather than only warning: hash-map keys that this
    /// thread took from the OS before the simulation was built fail the
    /// first [`Sim::block_on`] with [`Error::StaleHashKeys`]. Keys that an
    /// earlier simulation on the thread made from its seed only warn: the
    /// simulations on the thread still replay together, in order. See
    /// [Hash maps and determinism](crate#hash-maps-and-determinism).
    pub fn check_determinism(&mut self, check: bool) -> &mut Self {
        self.check_determinism = check;
        self
    }

    /// Keeps only the newest events of the trace (and the digest of them
    /// all), unless the determinism check is on, which compares every event.
    ///
    /// Only for runs whose [`Sim::trace`](crate::Sim::trace) no code will
    /// read: the runner sets it where the test never holds the `Sim`.
    pub(crate) fn bounded_trace(&mut self) -> &mut Self {
        self.bounded_trace = true;
        self
    }

    /// Makes room in the trace for `events` events and `origins` origins
    /// before the run: the runner gives the second run of a checked seed the
    /// size of the first, so its trace is allocated once instead of growing.
    /// Nothing the program sees changes.
    pub(crate) fn reserve_trace(&mut self, events: usize, origins: usize) -> &mut Self {
        self.reserve_trace = Some((events, origins));
        self
    }

    /// Builds the simulation, with its own compio runtime.
    ///
    /// With `--cfg compio_sim` it also creates the simulated network and
    /// disks, which compio uses while the simulation runs.
    ///
    /// With `--cfg compio_sim` on Linux it also checks that this thread
    /// makes its `std` hash-map keys inside the simulation, from the seed.
    /// If they were made before (by earlier code or an earlier simulation on
    /// the same thread), maps iterate in an order the seed does not decide:
    /// it warns once per thread, or, under
    /// [`check_determinism`](Self::check_determinism), the run fails. Build
    /// each simulation on a fresh thread, with
    /// [`on_fresh_thread`](crate::on_fresh_thread) as the runner does. See
    /// [Hash maps and determinism](crate#hash-maps-and-determinism).
    pub fn build(&self) -> io::Result<Sim> {
        let clock = Arc::new(VirtualClock::new());
        let shared = Rc::new(Shared::new(self.seed, clock.clone(), self.scheduling));
        shared.set_wall_epoch(
            self.wall_clock
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap_or_default(),
        );
        shared.set_escapes(self.escapes.clone());
        shared.set_clock_spin(self.clock_spin);
        shared.set_tracing(self.check_determinism);
        if self.bounded_trace && !self.check_determinism {
            shared.bound_trace();
        }
        if let Some((events, origins)) = self.reserve_trace {
            shared.reserve_trace(events, origins);
        }
        for (name, planned) in &self.buggify.forces {
            shared.forces.apply(&shared, name, planned.forcing());
        }
        shared
            .forces
            .set_allow_unreached(self.buggify.allow_unreached);
        // Build inside the simulation: the runtime makes hash maps, and on a
        // new thread the first one draws the thread's hash keys from the
        // simulation's entropy.
        let entered_sim = context::enter(shared.clone());
        shared.set_in_setup(true);
        let stale_hash_keys = stale_hash_keys(self.seed, self.check_determinism);
        #[cfg(compio_sim)]
        let (world, context) = {
            let world = Rc::new(World::new(shared.clone(), self.world.clone()));
            shared.set_world(&world);
            let context = compio::driver::sim::SimContext::new(world.clone())?;
            // The interposed `close` reports every close of a placeholder, so
            // the driver looks for closed ones only after a report.
            context.closes_are_reported();
            (world, context)
        };
        // The runtime's driver keeps the context it is built in.
        #[cfg(compio_sim)]
        let entered = context.enter();
        let mut runtime = RuntimeBuilder::new();
        runtime
            .clock(clock)
            .on_unobserved_panic(crate::process::unread_panic_handler());
        let traced = self.check_determinism.then_some(None);
        if let Some(factory) = self.scheduling.factory(traced) {
            runtime.scheduler(factory);
        }
        let runtime = runtime.build()?;
        #[cfg(compio_sim)]
        drop(entered);
        shared.set_in_setup(false);
        drop(entered_sim);
        Ok(Sim {
            runtime: Some(runtime),
            shared,
            io_grace: self.io_grace,
            time_limit: self.time_limit,
            livelock_limit: self.livelock_limit,
            picker: RefCell::new(RuntimePicker::new(self.scheduling)),
            runtimes: RefCell::new(None),
            stale_hash_keys: Cell::new(stale_hash_keys),
            #[cfg(compio_sim)]
            world,
            #[cfg(compio_sim)]
            context,
            #[cfg(compio_sim)]
            ready: RefCell::new(None),
            #[cfg(compio_sim)]
            ready_on: Cell::new(false),
        })
    }
}

/// Whether the run must fail because this thread's hash-map keys predate
/// the simulation (`check`), after warning once per thread when they do and
/// it need not. Keys the runner made from `seed` before the build count as
/// the simulation's own.
///
/// Keys an earlier simulation on the thread made came from its seed: the
/// simulations on the thread replay as a sequence, though not one alone.
/// They only warn, once per thread, with or without the check.
///
/// Only the libc hooks see where the keys come from; without them the keys
/// are the OS's anyway.
fn stale_hash_keys(seed: u64, check: bool) -> bool {
    #[cfg(all(compio_sim, target_os = "linux"))]
    {
        use crate::interpose::entropy::{HashKeys, hash_keys};

        thread_local! {
            static WARNED: Cell<bool> = const { Cell::new(false) };
            static WARNED_EARLIER: Cell<bool> = const { Cell::new(false) };
        }
        match hash_keys(seed) {
            HashKeys::ThisSeed => return false,
            HashKeys::EarlierSimulation => {
                if !WARNED_EARLIER.with(|warned| warned.replace(true)) {
                    eprintln!("compio-sim: warning: {EARLIER_SIMULATION_KEYS}");
                }
                return false;
            }
            HashKeys::Os => {}
        }
        if check {
            return true;
        }
        if !WARNED.with(|warned| warned.replace(true)) {
            eprintln!("compio-sim: warning: {}", Error::StaleHashKeys);
        }
    }
    let _ = (seed, check);
    false
}

/// The warning for hash-map keys an earlier simulation on the thread made.
#[cfg(all(compio_sim, target_os = "linux"))]
const EARLIER_SIMULATION_KEYS: &str = "this thread's hash-map keys (std's RandomState) were \
    made by an earlier simulation on it, from that simulation's seed: the simulations on this \
    thread replay together, in order, but this one does not replay alone from its seed; build \
    each simulation on a fresh thread (compio_sim::on_fresh_thread) to replay it alone";
