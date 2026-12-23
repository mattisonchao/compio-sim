use std::cell::{Cell, RefCell};
use std::future::Future;
use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
use std::pin::{Pin, pin};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::{Context, Poll, Waker};
use std::time::Duration;

use compio::runtime::Runtime;

use crate::context;
use crate::context::{Active, Shared};
use crate::sched::RuntimePicker;
use crate::trace::{Actor, Trace};
#[cfg(compio_sim)]
use crate::world::World;

mod builder;
mod deadline;
mod error;
mod root_wake;

pub use self::builder::Builder;
pub use self::error::{Error, LivelockCause};
use self::root_wake::RootWake;

/// The runtimes the run loop goes through: the root's, then each booted
/// process core's.
type RuntimeList = Rc<[(Active, Runtime)]>;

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
        self.block_on_until(future, None)
            .map(|output| output.expect("without a deadline the future runs to completion"))
    }

    /// Runs `future` as [`block_on`](Self::block_on) does, but stops when
    /// the next timer or event falls after `deadline`: `None` then.
    pub(crate) fn block_on_until<F: Future>(
        &mut self,
        future: F,
        deadline: Option<Duration>,
    ) -> Result<Option<F::Output>, Error> {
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
            runtime.enter(|| self.drive(runtime, future, deadline))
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

    fn drive<F: Future>(
        &self,
        runtime: &Runtime,
        future: F,
        deadline: Option<Duration>,
    ) -> Result<Option<F::Output>, Error> {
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
                return Ok(Some(output));
            }
            // As after a tick: reap what the future just cancelled.
            #[cfg(compio_sim)]
            if self.world.take_cancelled() {
                runtime.poll_with(Some(Duration::ZERO));
            }
            let runtimes = self.runtimes(runtime);
            if self.tick_ready(&runtimes) || root.is_woken() {
                continue;
            }
            // Nothing is queued. Pick up finished I/O, expired timers,
            // deferred and cross-thread wakes in every runtime that has any.
            // A runtime with none would do nothing: skipping it changes
            // nothing, in order or otherwise.
            for (process, rt) in runtimes.iter() {
                #[cfg(compio_sim)]
                if runtimes.len() > 1 && !self.world.needs_poll(rt) {
                    continue;
                }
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
                            //
                            // A close that no libc hook saw (a raw system
                            // call) has not reached the world either. A
                            // report that names no fd makes each driver look
                            // at every placeholder on this poll; with all
                            // closes reported, it finds nothing new.
                            compio::driver::sim::report_close();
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
                if self.stop_before(deadline, next) {
                    return Ok(None);
                }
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
                    if self.stop_before(deadline, wait) {
                        return Ok(None);
                    }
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
    fn tick_ready(&self, runtimes: &[(Active, Runtime)]) -> bool {
        let Some(index) = self.picker.borrow_mut().pick_ready(runtimes) else {
            return false;
        };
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
