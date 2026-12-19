use std::{
    future::Future,
    io,
    panic::{AssertUnwindSafe, catch_unwind, resume_unwind},
    pin::pin,
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    task::{Context, Poll, Wake, Waker},
    time::Duration,
};

use compio::runtime::{Runtime, RuntimeBuilder};

#[cfg(compio_sim)]
use crate::world::{self, World};
use crate::{Scheduling, clock::VirtualClock, context, context::Shared, trace::Trace};

/// How long, in real time, an idle simulation waits for real I/O by default.
const DEFAULT_IO_GRACE: Duration = Duration::from_millis(100);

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
    #[cfg(compio_sim)]
    udp_loss: f64,
    scheduling: Scheduling,
}

impl Default for Builder {
    fn default() -> Self {
        Self::new()
    }
}

impl Builder {
    /// A builder with seed 0, the default I/O grace period and no time limit.
    pub fn new() -> Self {
        Self {
            seed: 0,
            io_grace: DEFAULT_IO_GRACE,
            time_limit: None,
            #[cfg(compio_sim)]
            udp_loss: 0.0,
            scheduling: Scheduling::Random,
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
    /// pass `limit`. Off by default.
    ///
    /// Use it to stop code that keeps a timer going forever, which never
    /// deadlocks but never finishes either.
    pub fn time_limit(&mut self, limit: Duration) -> &mut Self {
        self.time_limit = Some(limit);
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

    /// Sets how runnable tasks are ordered. Defaults to
    /// [`Scheduling::Random`].
    pub fn scheduling(&mut self, scheduling: Scheduling) -> &mut Self {
        self.scheduling = scheduling;
        self
    }

    /// Builds the simulation, with its own compio runtime.
    ///
    /// With `--cfg compio_sim` it also creates the simulated network and
    /// disks, which compio uses while the simulation runs.
    pub fn build(&self) -> io::Result<Sim> {
        let clock = Arc::new(VirtualClock::new());
        let shared = Rc::new(Shared::new(self.seed, clock.clone()));
        #[cfg(compio_sim)]
        let (world, context) = {
            let config = world::Config {
                udp_loss: self.udp_loss,
                ..world::Config::default()
            };
            let world = Rc::new(World::new(shared.clone(), config));
            shared.set_world(&world);
            let context = compio::driver::sim::SimContext::new(world.clone())?;
            (world, context)
        };
        // The runtime's driver keeps the context it is built in.
        #[cfg(compio_sim)]
        let entered = context.enter();
        let mut runtime = RuntimeBuilder::new();
        runtime.clock(clock);
        if let Some(factory) = self.scheduling.factory() {
            runtime.scheduler(factory);
        }
        let runtime = runtime.build()?;
        #[cfg(compio_sim)]
        drop(entered);
        Ok(Sim {
            runtime: Some(runtime),
            shared,
            io_grace: self.io_grace,
            time_limit: self.time_limit,
            #[cfg(compio_sim)]
            world,
            #[cfg(compio_sim)]
            context,
        })
    }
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
    #[cfg(compio_sim)]
    world: Rc<World>,
    #[cfg(compio_sim)]
    context: compio::driver::sim::SimContext,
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

    /// The events recorded so far.
    pub fn trace(&self) -> Trace {
        self.shared.trace()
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
    /// [grace period](Builder::io_grace), and [`Error::TimeLimit`] if virtual
    /// time would pass the [limit](Builder::time_limit).
    ///
    /// # Panics
    ///
    /// Resumes a panic of `future`; tasks still alive are dropped first and
    /// the simulation cannot be used again. Also panics if called after that.
    pub fn block_on<F: Future>(&mut self, future: F) -> Result<F::Output, Error> {
        let runtime = self
            .runtime
            .as_ref()
            .expect("compio-sim: the simulation was torn down by an earlier panic");
        let _entered = context::enter(self.shared.clone());
        #[cfg(compio_sim)]
        let _world = self.context.enter();
        let result = catch_unwind(AssertUnwindSafe(|| {
            runtime.enter(|| self.drive(runtime, future))
        }));
        match result {
            Ok(result) => result,
            Err(payload) => {
                // Drop the remaining tasks now that the unwind is over.
                drop(self.runtime.take());
                resume_unwind(payload)
            }
        }
    }

    fn drive<F: Future>(&self, runtime: &Runtime, future: F) -> Result<F::Output, Error> {
        let root = Arc::new(RootWake {
            woken: AtomicBool::new(true),
            driver: runtime.waker(),
        });
        let waker = Waker::from(root.clone());
        let mut cx = Context::from_waker(&waker);
        let mut future = pin!(future);

        loop {
            if root.woken.swap(false, Ordering::AcqRel)
                && let Poll::Ready(output) = future.as_mut().poll(&mut cx)
            {
                self.run(runtime);
                return Ok(output);
            }
            if self.run(runtime) || root.is_woken() {
                continue;
            }
            // Pick up finished I/O, expired timers and deferred wakes, and run
            // whatever they woke.
            runtime.poll_with(Some(Duration::ZERO));
            if self.run(runtime) || root.is_woken() {
                continue;
            }

            // No task is queued: only a timer or a world event can make
            // progress. The world jumps the clock to the earlier of the two.
            #[cfg(compio_sim)]
            {
                let timer = runtime.current_timeout();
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
                            // submitted ops the driver has not offered to the
                            // world yet. Poll once more without a timeout: the
                            // driver asks the world to wait only when it has
                            // nothing to do.
                            runtime.poll_with(None);
                            if self.world.driver_was_busy() || runtime.run() || root.is_woken() {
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
                    return Err(Error::TimeLimit { limit });
                }
                runtime.poll_with(timer);
            }
            #[cfg(not(compio_sim))]
            match runtime.current_timeout() {
                Some(Duration::ZERO) => {}
                Some(wait) => {
                    if let Some(limit) = self.time_limit
                        && self.elapsed() + wait > limit
                    {
                        return Err(Error::TimeLimit { limit });
                    }
                    self.shared.advance(wait);
                }
                None => {
                    if !self.wait_for_io(runtime) {
                        return Err(Error::Deadlock {
                            elapsed: self.elapsed(),
                        });
                    }
                }
            }
        }
    }

    /// Runs a batch of tasks and returns whether more are queued. Resumes the
    /// panic of a process, if one panicked.
    fn run(&self, runtime: &Runtime) -> bool {
        let more = runtime.run();
        if let Some(payload) = self.shared.take_panic() {
            resume_unwind(payload);
        }
        more
    }

    /// Waits up to the grace period for real I/O and reports whether anything
    /// arrived.
    #[cfg(not(compio_sim))]
    fn wait_for_io(&self, runtime: &Runtime) -> bool {
        use std::time::Instant;

        if self.io_grace.is_zero() {
            return false;
        }
        let start = Instant::now();
        runtime.poll_with(Some(self.io_grace));
        // The driver returns early only when something completed or woke it.
        start.elapsed() < self.io_grace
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
    #[error("virtual time would pass the limit of {limit:?}")]
    TimeLimit {
        /// The configured limit.
        limit: Duration,
    },
}
