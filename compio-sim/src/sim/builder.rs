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
        let stale_hash_keys = stale_hash_keys(self.seed, self.check_determinism);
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
        })
    }
}

/// Whether the run must fail because this thread's hash-map keys predate
/// the simulation (`check`), after warning once per thread when they do and
/// it need not. Keys the runner made from `seed` before the build count as
/// the simulation's own.
///
/// Only the libc hooks see where the keys come from; without them the keys
/// are the OS's anyway.
fn stale_hash_keys(seed: u64, check: bool) -> bool {
    #[cfg(all(compio_sim, target_os = "linux"))]
    {
        thread_local! {
            static WARNED: Cell<bool> = const { Cell::new(false) };
        }
        if !crate::interpose::entropy::hash_keys_were_made()
            || crate::interpose::entropy::hash_keys_are_from(seed)
        {
            return false;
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
