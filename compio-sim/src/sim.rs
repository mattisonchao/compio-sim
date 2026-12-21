use std::cell::{Cell, RefCell};
use std::future::Future;
use std::io;
use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
use std::pin::{Pin, pin};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::{Context, Poll, Wake, Waker};
use std::time::{Duration, SystemTime};

use compio::runtime::{Runtime, RuntimeBuilder};

use crate::clock::VirtualClock;
use crate::context::{Active, DEFAULT_WALL_EPOCH, Shared};
use crate::escape::{Escape, Escapes};
use crate::sched::RuntimePicker;
use crate::trace::{Actor, Trace};
#[cfg(compio_sim)]
use crate::world::{self, World};
use crate::{Scheduling, context};

/// How long, in real time, an idle simulation waits for real I/O by default.
const DEFAULT_IO_GRACE: Duration = Duration::from_millis(100);

/// The runtimes the run loop goes through: the root's, then each booted
/// process core's.
type RuntimeList = Rc<[(Active, Runtime)]>;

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
    #[cfg(compio_sim)]
    udp_loss: f64,
    #[cfg(compio_sim)]
    cancelled_accept_lands: f64,
    #[cfg(compio_sim)]
    max_read_chunk: usize,
    #[cfg(compio_sim)]
    net_latency: (Duration, Duration),
    #[cfg(compio_sim)]
    connect_timeout: Option<Duration>,
    #[cfg(compio_sim)]
    time_wait: Option<Duration>,
    scheduling: Scheduling,
    buggify: crate::buggify::Plan,
    check_determinism: bool,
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
            udp_loss: 0.0,
            #[cfg(compio_sim)]
            cancelled_accept_lands: 0.0,
            #[cfg(compio_sim)]
            max_read_chunk: usize::MAX,
            #[cfg(compio_sim)]
            net_latency: world::Config::default().net_latency,
            #[cfg(compio_sim)]
            connect_timeout: None,
            #[cfg(compio_sim)]
            time_wait: world::Config::default().time_wait,
            scheduling: Scheduling::Random,
            buggify: crate::buggify::Plan::default(),
            check_determinism: false,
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

    /// Loses each UDP datagram on the simulated network with probability `p`
    /// (`--cfg compio_sim` only). Which datagrams are lost follows from the
    /// seed. Off by default.
    #[cfg(compio_sim)]
    pub fn udp_loss(&mut self, p: f64) -> &mut Self {
        self.udp_loss = p;
        self
    }

    /// Makes a cancelled accept still take a connection with probability `p`
    /// (`--cfg compio_sim` only). On io_uring an accept can complete in the
    /// kernel just as it is cancelled; the driver then closes the
    /// connection it got, so its client sees the connection reset or closed
    /// although no accept returned it. With this fault, when an accept that
    /// waits on a listener is cancelled (its future dropped, or its process
    /// killed) while a connection is queued, the head of the queue is taken
    /// and closed with probability `p`. Off by default, so seeds without it
    /// draw nothing more.
    ///
    /// [`net::set_cancelled_accept_lands`](crate::net::set_cancelled_accept_lands)
    /// changes it while the simulation runs.
    #[cfg(compio_sim)]
    pub fn cancelled_accept_lands(&mut self, p: f64) -> &mut Self {
        self.cancelled_accept_lands = p;
        self
    }

    /// Caps how many bytes one read of a simulated TCP or Unix stream returns
    /// (`--cfg compio_sim` only). Below the cap, a read returns between one
    /// byte and what has arrived, as much as the buffer holds; the amount
    /// follows from the seed. Unlimited by default; zero counts as one.
    ///
    /// Small caps exercise code that must cope with short reads.
    #[cfg(compio_sim)]
    pub fn max_read_chunk(&mut self, bytes: usize) -> &mut Self {
        self.max_read_chunk = bytes;
        self
    }

    /// Sets the range the one-way delay of each packet on the simulated
    /// network is drawn from (`--cfg compio_sim` only). Defaults to 50 µs to
    /// 2 ms. Equal bounds give every packet the same delay, and zero
    /// delivers packets at once. Unix sockets never have a delay, and
    /// [`net::add_latency`](crate::net::add_latency) adds to this.
    ///
    /// # Panics
    ///
    /// Panics if `min` is greater than `max`.
    #[cfg(compio_sim)]
    pub fn net_latency(&mut self, min: Duration, max: Duration) -> &mut Self {
        assert!(
            min <= max,
            "compio-sim: net_latency min {min:?} is greater than max {max:?}"
        );
        self.net_latency = (min, max);
        self
    }

    /// Sets how long a TCP connect on the simulated network waits for its
    /// handshake before it fails with
    /// [`TimedOut`](std::io::ErrorKind::TimedOut) (`--cfg compio_sim`
    /// only), as the kernel gives up after its SYN retries.
    ///
    /// `None`, the default, waits as long as it takes: a connect across a
    /// [partition](crate::net::partition) completes once it heals. A refused
    /// connect fails at once either way.
    #[cfg(compio_sim)]
    pub fn connect_timeout(&mut self, timeout: impl Into<Option<Duration>>) -> &mut Self {
        self.connect_timeout = timeout.into();
        self
    }

    /// Sets how long a TCP connection on the simulated network stays in
    /// TIME_WAIT after the side that closes first closes it (`--cfg
    /// compio_sim` only). Meanwhile its address stays held: a `bind` to it
    /// fails with [`AddrInUse`](std::io::ErrorKind::AddrInUse) unless both
    /// sockets set `SO_REUSEADDR` (or both `SO_REUSEPORT`), as on Linux.
    ///
    /// Defaults to 60 seconds of virtual time, Linux's `TCP_TIMEWAIT_LEN`.
    /// `None` turns TIME_WAIT off; open connections still hold their
    /// address.
    #[cfg(compio_sim)]
    pub fn time_wait(&mut self, duration: impl Into<Option<Duration>>) -> &mut Self {
        self.time_wait = duration.into();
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
    /// thread made before the simulation was built fail the first
    /// [`Sim::block_on`] with [`Error::StaleHashKeys`]. See
    /// [Hash maps and determinism](crate#hash-maps-and-determinism).
    pub fn check_determinism(&mut self, check: bool) -> &mut Self {
        self.check_determinism = check;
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
        let stale_hash_keys = stale_hash_keys(self.check_determinism);
        #[cfg(compio_sim)]
        let (world, context) = {
            let config = world::Config {
                udp_loss: self.udp_loss,
                cancelled_accept_lands: self.cancelled_accept_lands,
                max_read_chunk: self.max_read_chunk,
                net_latency: self.net_latency,
                connect_timeout: self.connect_timeout,
                time_wait: self.time_wait,
                ..world::Config::default()
            };
            let world = Rc::new(World::new(shared.clone(), config));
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
        runtime.clock(clock);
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
        })
    }
}

/// Whether the run must fail because this thread's hash-map keys predate
/// the simulation (`check`), after warning once per thread when they do and
/// it need not.
///
/// Only the libc hooks see where the keys come from; without them the keys
/// are the OS's anyway.
fn stale_hash_keys(check: bool) -> bool {
    #[cfg(all(compio_sim, target_os = "linux"))]
    {
        thread_local! {
            static WARNED: Cell<bool> = const { Cell::new(false) };
        }
        if !crate::interpose::entropy::hash_keys_were_made() {
            return false;
        }
        if check {
            return true;
        }
        if !WARNED.with(|warned| warned.replace(true)) {
            eprintln!("compio-sim: warning: {}", Error::StaleHashKeys);
        }
    }
    let _ = check;
    false
}

/// A deterministic simulation on a compio runtime.
///
/// Tasks run on one thread, in an order drawn from the seed (see
/// [`Scheduling`](crate::Scheduling)). When none can run, virtual
/// time jumps straight to the next timer instead of sleeping, so hours of
/// timeouts pass in microseconds. Random values come from
/// [`rand`](crate::rand), seeded from [`Builder::seed`], and every jump and
/// draw is recorded in a [`Trace`].
///
/// # Limitations
///
/// Only time and randomness are simulated. Real I/O — sockets, files, blocking
/// tasks, other threads — still goes to the kernel and completes in real
/// time, and code that reads [`std::time::Instant`] or
/// [`std::time::SystemTime`] directly sees real time. A simulation that uses
/// them is not guaranteed to replay from its seed; see [`Builder::io_grace`].
#[derive(Debug)]
pub struct Sim {
    // `None` once a panic tore the runtime down.
    runtime: Option<Runtime>,
    shared: Rc<Shared>,
    // Unused with `--cfg compio_sim`, where no real I/O happens.
    #[cfg_attr(compio_sim, allow(dead_code))]
    io_grace: Duration,
    time_limit: Option<Duration>,
    livelock_limit: Option<u64>,
    // Chooses the runtime to tick when several have work.
    picker: RefCell<RuntimePicker>,
    // The list of runtimes the run loop goes through, with the cluster's
    // runtimes version it was built for.
    runtimes: RefCell<Option<(u64, RuntimeList)>>,
    // The thread's hash-map keys predate the simulation and the
    // determinism check is on: the first `block_on` fails.
    stale_hash_keys: Cell<bool>,
    #[cfg(compio_sim)]
    world: Rc<World>,
    #[cfg(compio_sim)]
    context: compio::driver::sim::SimContext,
}

impl Drop for Sim {
    fn drop(&mut self) {
        let _entered = context::enter(self.shared.clone());
        #[cfg(compio_sim)]
        let _world = self.context.enter();
        self.tear_down();
    }
}

impl Sim {
    /// The seed of this simulation.
    pub fn seed(&self) -> u64 {
        self.shared.seed
    }

    /// Virtual time elapsed since the simulation was built.
    pub fn elapsed(&self) -> Duration {
        self.shared.clock.elapsed()
    }

    /// Checks that every `buggify!` failpoint forced in this simulation was
    /// reached by a site; the runner calls it after a test passes.
    ///
    /// # Errors
    ///
    /// Returns [`Error::ForcedUnreached`] with the names that were forced but
    /// never reached, unless that was
    /// [allowed](crate::buggify::allow_unreached). Without `--cfg compio_sim`
    /// no site can reach a name, and it always returns `Ok`.
    pub fn check_forced(&self) -> Result<(), Error> {
        let names = self.shared.forces.unreached();
        if names.is_empty() {
            Ok(())
        } else {
            Err(Error::ForcedUnreached { names })
        }
    }

    /// The events recorded so far.
    pub fn trace(&self) -> Trace {
        self.shared.trace()
    }

    /// A hash of the payload of every UDP datagram sent on the simulated
    /// network so far, in order, lost ones included (`--cfg compio_sim`
    /// only). Two runs of a seed send the same bytes when their digests
    /// agree; the runner's determinism check compares them.
    #[cfg(compio_sim)]
    pub fn datagram_digest(&self) -> u64 {
        self.world.datagram_digest()
    }

    /// Runs `f` inside the simulation without driving it.
    ///
    /// compio sets up some futures when they are made rather than when they
    /// are first polled — a timer reads the clock in `sleep` — so they must be
    /// made inside the runtime. `enter` allows that, and lets code spawn tasks
    /// that start on the next [`block_on`](Self::block_on).
    ///
    /// ```
    /// use std::time::Duration;
    ///
    /// let mut sim = compio_sim::Builder::new().build().unwrap();
    /// let nap = sim.enter(|| compio::time::sleep(Duration::from_secs(5)));
    /// sim.block_on(nap).unwrap();
    /// assert_eq!(sim.elapsed(), Duration::from_secs(5));
    /// ```
    ///
    /// # Panics
    ///
    /// Panics if an earlier panic tore the simulation down.
    pub fn enter<T>(&self, f: impl FnOnce() -> T) -> T {
        let runtime = self
            .runtime
            .as_ref()
            .expect("compio-sim: the simulation was torn down by an earlier panic");
        let _entered = context::enter(self.shared.clone());
        #[cfg(compio_sim)]
        let _world = self.context.enter();
        let _root = self.shared.root_guard(runtime);
        runtime.enter(f)
    }

    /// Runs `future` to completion inside the simulation.
    ///
    /// Tasks it spawns run alongside it and stay alive for later calls.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Deadlock`] if `future` is still pending when nothing
    /// can run, no timer is pending and no real I/O finished within the
    /// [grace period](Builder::io_grace), [`Error::TimeLimit`] if virtual
    /// time would pass the [limit](Builder::time_limit), and
    /// [`Error::Livelock`] if it took [too many steps](Builder::livelock_limit)
    /// without time moving. The first call returns [`Error::StaleHashKeys`]
    /// if the [determinism check](Builder::check_determinism) found this
    /// thread's hash-map keys made before the simulation.
    ///
    /// # Panics
    ///
    /// Resumes a panic of `future`; tasks still alive are dropped first and
    /// the simulation cannot be used again. Also panics if called after that.
    pub fn block_on<F: Future>(&mut self, future: F) -> Result<F::Output, Error> {
        if self.stale_hash_keys.take() {
            return Err(Error::StaleHashKeys);
        }
        let runtime = self
            .runtime
            .as_ref()
            .expect("compio-sim: the simulation was torn down by an earlier panic");
        let _entered = context::enter(self.shared.clone());
        #[cfg(compio_sim)]
        let _world = self.context.enter();
        let root = self.shared.root_guard(runtime);
        // Catch a panic to drop the simulation's tasks on this thread before
        // the panic goes on.
        #[allow(
            clippy::disallowed_methods,
            reason = "tears the runtime down, then re-raises"
        )]
        let result = catch_unwind(AssertUnwindSafe(|| {
            runtime.enter(|| self.drive(runtime, future))
        }));
        // A clock spin past its limit ends the run, by a panic out of the
        // clock read or after code caught that panic.
        if let Some(reads) = self.shared.take_clock_spin_failure() {
            if result.is_err() {
                drop(root);
                self.tear_down();
            }
            return Err(Error::Livelock {
                steps: reads,
                elapsed: self.elapsed(),
                cause: LivelockCause::ClockSpin,
            });
        }
        match result {
            Ok(result) => match self.shared.take_escape() {
                Some(escape) => Err(Error::Escape(Box::new(escape))),
                None => result,
            },
            Err(payload) => {
                // The guard holds the root runtime too; let it go first.
                drop(root);
                // Drop the remaining tasks now that the unwind is over.
                self.tear_down();
                resume_unwind(payload)
            }
        }
    }

    /// Drop every runtime of the simulation with the tasks left on it: the
    /// processes', then the root's.
    ///
    /// The simulation keeps the processes' runtimes, and their drivers keep
    /// its world, which keeps the simulation's state: a cycle that would
    /// otherwise outlive the simulation, with every socket and fd it holds.
    fn tear_down(&mut self) {
        // The run loop's list holds every runtime too.
        self.runtimes.get_mut().take();
        let processes = self.shared.cluster.borrow_mut().take_runtimes();
        drop(processes);
        drop(self.runtime.take());
    }

    fn drive<F: Future>(&self, runtime: &Runtime, future: F) -> Result<F::Output, Error> {
        let root = Arc::new(RootWake {
            woken: AtomicBool::new(true),
            driver: runtime.waker(),
        });
        let waker = Waker::from(root.clone());
        let mut cx = Context::from_waker(&waker);
        let mut future = pin!(future);
        // When virtual time last moved, and the steps taken since.
        let mut still = (self.elapsed(), 0u64);

        loop {
            self.shared.step_clock_reads();
            if let Some(limit) = self.livelock_limit {
                let now = self.elapsed();
                if now != still.0 {
                    still = (now, 0);
                }
                still.1 += 1;
                if still.1 > limit {
                    return Err(Error::Livelock {
                        steps: limit,
                        elapsed: now,
                        cause: LivelockCause::Steps,
                    });
                }
            }
            if root.woken.swap(false, Ordering::AcqRel)
                && let Poll::Ready(output) = self.poll_root(future.as_mut(), &mut cx)
            {
                self.tick(None, runtime);
                return Ok(output);
            }
            // As after a tick: reap what the future just cancelled.
            #[cfg(compio_sim)]
            if self.world.take_cancelled() {
                runtime.poll_with(Some(Duration::ZERO));
            }
            let runtimes = self.runtimes(runtime);
            if self.step(&runtimes) || root.is_woken() {
                continue;
            }
            // Nothing is queued. Pick up finished I/O, expired timers,
            // deferred and cross-thread wakes in every runtime.
            for (process, rt) in runtimes.iter() {
                self.shared
                    .as_active(*process, || rt.poll_with(Some(Duration::ZERO)));
            }
            if Self::any_scheduled(&runtimes) || root.is_woken() {
                continue;
            }
            for (process, rt) in runtimes.iter() {
                self.tick(*process, rt);
            }
            if Self::any_scheduled(&runtimes) || root.is_woken() {
                continue;
            }

            // No task is queued: only a timer or a world event can make
            // progress.
            let timer = runtimes
                .iter()
                .filter_map(|(_, rt)| rt.current_timeout())
                .min();
            #[cfg(compio_sim)]
            {
                if timer == Some(Duration::ZERO) {
                    continue;
                }
                let next = match (timer, self.world.next_event_in()) {
                    (Some(t), Some(e)) => t.min(e),
                    (t, e) => match t.or(e) {
                        Some(next) => next,
                        None => {
                            // `run` only reports whether tasks are still
                            // queued, so the tasks it last ran may have
                            // submitted ops the drivers have not offered to
                            // the world yet. Poll once more without a
                            // timeout: a driver asks the world to wait only
                            // when it has nothing to do.
                            for (process, rt) in runtimes.iter() {
                                self.shared.as_active(*process, || rt.poll_with(None));
                            }
                            if self.world.driver_was_busy()
                                || Self::any_scheduled(&runtimes)
                                || root.is_woken()
                            {
                                continue;
                            }
                            return Err(Error::Deadlock {
                                elapsed: self.elapsed(),
                            });
                        }
                    },
                };
                if let Some(limit) = self.time_limit
                    && self.elapsed() + next > limit
                {
                    return Err(Error::TimeLimit {
                        seed: self.seed(),
                        limit,
                    });
                }
                // The world jumps the clock to the earlier of the two.
                runtime.poll_with(timer);
            }
            #[cfg(not(compio_sim))]
            match timer {
                Some(Duration::ZERO) => {}
                Some(wait) => {
                    if let Some(limit) = self.time_limit
                        && self.elapsed() + wait > limit
                    {
                        return Err(Error::TimeLimit {
                            seed: self.seed(),
                            limit,
                        });
                    }
                    self.shared.advance(wait);
                }
                None => {
                    if !self.wait_for_io(&runtimes) {
                        return Err(Error::Deadlock {
                            elapsed: self.elapsed(),
                        });
                    }
                }
            }
        }
    }

    /// The root runtime, then the runtime of every process that has booted.
    ///
    /// The run loop asks at every step, and the list changes only when a
    /// process boots for the first time, so it is built once per change.
    fn runtimes(&self, root: &Runtime) -> RuntimeList {
        let cluster = self.shared.cluster.borrow();
        let version = cluster.runtimes_version();
        let mut cache = self.runtimes.borrow_mut();
        if let Some((cached, runtimes)) = &*cache
            && *cached == version
        {
            return runtimes.clone();
        }
        let runtimes: RuntimeList = std::iter::once((None, root.clone()))
            .chain(
                cluster
                    .runtimes()
                    .into_iter()
                    .map(|(process, rt)| (Some(process), rt)),
            )
            .collect();
        *cache = Some((version, runtimes.clone()));
        runtimes
    }

    fn any_scheduled(runtimes: &[(Active, Runtime)]) -> bool {
        runtimes.iter().any(|(_, rt)| rt.has_scheduled_tasks())
    }

    /// Runs one tick of a runtime that has tasks queued, and returns whether
    /// there was one. With several, the choice follows the scheduling: drawn
    /// from the seed, or in turn.
    fn step(&self, runtimes: &[(Active, Runtime)]) -> bool {
        let ready: Vec<_> = runtimes
            .iter()
            .enumerate()
            .filter(|(_, (_, rt))| rt.has_scheduled_tasks())
            .map(|(i, (key, _))| (i, *key))
            .collect();
        if ready.is_empty() {
            return false;
        }
        let index = self.picker.borrow_mut().pick(&ready);
        let (process, rt) = &runtimes[index];
        self.tick(*process, rt);
        true
    }

    /// Polls the future given to `block_on`, which is then what runs.
    fn poll_root<F: Future>(&self, future: Pin<&mut F>, cx: &mut Context<'_>) -> Poll<F::Output> {
        self.shared.set_actor(Actor::Root);
        let poll = future.poll(cx);
        self.shared.set_actor(Actor::RunLoop);
        poll
    }

    /// Runs a tick of `runtime` on behalf of `process`, and returns whether
    /// tasks are still queued. Resumes the panic of a process, if one
    /// panicked.
    fn tick(&self, process: Active, runtime: &Runtime) -> bool {
        let more = self
            .shared
            .as_active(process, || runtime.enter(|| runtime.run()));
        self.shared.set_actor(Actor::RunLoop);
        if let Some(payload) = self.shared.take_panic() {
            resume_unwind(payload);
        }
        // A cancelled op holds on to its resources, its socket's fd among
        // them, until the driver reaps it. compio's own `block_on` polls the
        // driver after each tick; do the same when this tick cancelled one,
        // so that a listener dropped with its accept cancelled closes, and
        // frees its address, before another task runs.
        #[cfg(compio_sim)]
        if self.world.take_cancelled() {
            self.shared
                .as_active(process, || runtime.poll_with(Some(Duration::ZERO)));
        }
        more
    }

    /// Waits up to the grace period for real I/O in any runtime and reports
    /// whether anything arrived.
    #[cfg(not(compio_sim))]
    #[allow(
        clippy::disallowed_methods,
        reason = "real I/O completes in real time, so the grace period is real time"
    )]
    fn wait_for_io(&self, runtimes: &[(Active, Runtime)]) -> bool {
        use std::time::Instant;

        if self.io_grace.is_zero() {
            return false;
        }
        // Each runtime waits for its share of the grace period. A driver
        // returns early only when something completed or woke it.
        let share = self.io_grace / runtimes.len() as u32;
        runtimes.iter().any(|(process, rt)| {
            let start = Instant::now();
            self.shared
                .as_active(*process, || rt.poll_with(Some(share)));
            start.elapsed() < share
        })
    }
}

/// Wakes the future passed to [`Sim::block_on`], which is polled directly
/// rather than spawned.
struct RootWake {
    woken: AtomicBool,
    // Wakes from other threads must also interrupt a driver waiting for I/O.
    driver: Waker,
}

impl RootWake {
    fn is_woken(&self) -> bool {
        self.woken.load(Ordering::Acquire)
    }
}

impl Wake for RootWake {
    fn wake(self: Arc<Self>) {
        self.wake_by_ref();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        if !self.woken.swap(true, Ordering::AcqRel) {
            self.driver.wake_by_ref();
        }
    }
}

/// Why a simulation could not finish.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
#[must_use]
pub enum Error {
    /// The future was pending, no task could run, no timer was pending and no
    /// real I/O finished within the grace period.
    #[error(
        "deadlock at virtual time {elapsed:?}: the future is pending, no task can run and no \
         timer is pending"
    )]
    Deadlock {
        /// Virtual time elapsed when the deadlock was found.
        elapsed: Duration,
    },
    /// Virtual time would have passed the configured limit.
    #[error(
        "seed {seed}: virtual time would pass the limit of {limit:?}; raise it with \
         Builder::time_limit, or turn it off with Builder::time_limit(None)"
    )]
    TimeLimit {
        /// The seed of the simulation.
        seed: u64,
        /// The configured limit.
        limit: Duration,
    },
    /// The run made no progress: tasks kept waking each other without
    /// virtual time moving, or code busy-waited on the clock; see `cause`.
    #[error("livelock at virtual time {elapsed:?}: {steps} {cause}")]
    Livelock {
        /// The limit that was reached: scheduler steps without time moving
        /// ([`Builder::livelock_limit`]), or clock reads in one step
        /// ([`ClockSpin`](crate::time::ClockSpin)).
        steps: u64,
        /// Virtual time elapsed when the livelock was found.
        elapsed: Duration,
        /// What made no progress.
        cause: LivelockCause,
    },
    /// Code inside the simulation reached the real machine around compio.
    /// See [`escape`](crate::escape).
    #[error("{0}")]
    Escape(Box<Escape>),
    /// A `buggify!` failpoint was forced but no site reached it by the end
    /// of the run; see [`buggify`](mod@crate::buggify).
    #[error(
        "forced site {} never reached; force only failpoints the run reaches, or allow it with \
         compio_sim::buggify::allow_unreached",
        quoted(names)
    )]
    ForcedUnreached {
        /// The names forced and never reached, in order.
        names: Vec<String>,
    },
    /// The thread made its `std` hash-map keys before the simulation was
    /// built, so hash maps iterate in an order the seed does not decide.
    /// Returned under the [determinism check](Builder::check_determinism);
    /// see [Hash maps and determinism](crate#hash-maps-and-determinism).
    #[error(
        "this thread made its hash-map keys (std's RandomState) before the simulation was \
         built, so hash maps iterate in an order the seed does not decide and two runs of the \
         seed can differ; build each simulation on a fresh thread \
         (compio_sim::on_fresh_thread, as the runner does), or give maps that are iterated on \
         a wake path a fixed hasher (std::hash::BuildHasherDefault)"
    )]
    StaleHashKeys,
}

/// `names`, each quoted, separated by commas.
fn quoted(names: &[String]) -> String {
    let quoted: Vec<String> = names.iter().map(|name| format!("{name:?}")).collect();
    quoted.join(", ")
}

/// What an [`Error::Livelock`] found.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum LivelockCause {
    /// Tasks kept waking each other without waiting for time or I/O.
    #[error("steps without time moving")]
    Steps,
    /// Code read the clock over and over in one scheduler step: a busy-wait
    /// on the clock that never yields. See [`Builder::clock_spin`].
    #[error("clock reads in one scheduler step: code busy-waits on the clock")]
    ClockSpin,
}
