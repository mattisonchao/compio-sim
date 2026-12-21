//! Simulated processes: groups of tasks that crash and restart together.
//!
//! A process runs on a [`Machine`] and runs a `main` future, made by a
//! factory so that it can boot again after a crash. Every task it spawns, at
//! any depth, belongs to the process. [`kill`] drops all of them at once,
//! wherever they wait, as if the process had crashed; [`restart`] then boots a
//! fresh incarnation.
//!
//! ```
//! use std::time::Duration;
//!
//! use compio_sim::process;
//!
//! let mut sim = compio_sim::Builder::new().build().unwrap();
//! sim.block_on(async {
//!     let server = process::spawn("server", || async {
//!         compio::time::sleep(Duration::from_secs(3600)).await;
//!         unreachable!("killed before it wakes up");
//!     });
//!     compio::time::sleep(Duration::from_secs(1)).await;
//!     process::kill(server);
//!     assert!(!process::is_alive(server));
//! })
//! .unwrap();
//! ```
//!
//! # Cores
//!
//! A process has one or more cores, set with [`Builder::cores`]. Each core
//! is a compio runtime of its own, as in a thread-per-core program: `main`
//! runs on core 0, [`spawn_on_core`] starts work on another, and
//! [`core_index`] tells a task where it runs. Wakers and
//! channels work across cores, and a kill ends all of them together.
//! [`Process::stop_core`] ends one core while the others keep running.
//!
//! A panic in a process fails the whole simulation, like a panic of the
//! future given to [`Sim::block_on`](crate::Sim::block_on).
//!
//! The functions panic when called outside a simulation.

use std::any::Any;
use std::future::Future;
use std::rc::Rc;

use compio::runtime::{JoinError, JoinHandle, Runtime, RuntimeBuilder, TaskTag};

use crate::cluster::{self, Main};
use crate::context::{self, Shared};
use crate::lifecycle::{self, LifecycleEvent};
use crate::machine::{self, Machine};
use crate::trace::Event;

/// A simulated process.
///
/// A handle that stays valid across crashes and restarts. Processes of one
/// simulation are numbered from 0 in the order they were spawned.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Process(pub(crate) u32);

impl Process {
    /// The number of this process within its simulation.
    #[must_use]
    pub fn id(self) -> u32 {
        self.0
    }

    /// The name of the process, given to its [`Builder`], or
    /// `process-<number>` when that was empty.
    ///
    /// # Panics
    ///
    /// Panics when called outside the simulation of the process.
    #[must_use]
    pub fn name(self) -> String {
        context::with(|shared| shared.cluster.borrow().process(self).name.clone())
    }

    /// The machine the process runs on.
    ///
    /// # Panics
    ///
    /// Panics when called outside the simulation of the process.
    #[must_use]
    pub fn machine(self) -> Machine {
        context::with(|shared| shared.cluster.borrow().process(self).machine)
    }

    /// The number of cores of the process.
    ///
    /// # Panics
    ///
    /// Panics when called outside the simulation of the process.
    #[must_use]
    pub fn cores(self) -> usize {
        context::with(|shared| shared.cluster.borrow().process(self).cores)
    }

    /// Stops core `core` of the process while its other cores keep running,
    /// as when one thread of a thread-per-core server dies.
    ///
    /// Every task of the process on that core is dropped before any other
    /// task runs, including the calling task if it runs there; whoever awaits
    /// one of them gets [`JoinError::Cancelled`]. With `--cfg compio_sim`, the
    /// sockets the core holds close as if their process had died, so peers
    /// see EOF or a reset: those it opened or accepted, and those handed over
    /// to it and used there. Its listeners leave their `SO_REUSEPORT` groups,
    /// whose new connections go to the other cores. Its
    /// [`core_local!`](crate::core_local) values are dropped, as a dead
    /// thread's thread-locals are.
    ///
    /// The core stays stopped, and [`try_spawn_on_core`] onto it fails, until
    /// [`start_core`](Self::start_core) or the next boot of the process. The
    /// stop is recorded in the trace as [`Event::CoreStop`](crate::Event).
    /// Does nothing if the process is down or the core already stopped.
    ///
    /// # Panics
    ///
    /// Panics when called outside the simulation of the process, or if the
    /// process has no core `core`.
    pub fn stop_core(self, core: usize) {
        let stopped = context::with(|shared| {
            let stopped = {
                let mut cluster = shared.cluster.borrow_mut();
                let state = cluster.process_mut(self);
                check_core(self, state.cores, core);
                if !state.alive || !state.stopped_cores.insert(core) {
                    return None;
                }
                Some((
                    state.runtimes[core].clone(),
                    cluster::tag(self, state.incarnation),
                ))
            };
            shared.record(Event::CoreStop {
                process: self,
                core,
            });
            stopped
        });
        if let Some((runtime, tag)) = stopped {
            runtime.cancel_tagged(tag);
            #[cfg(compio_sim)]
            context::with(|shared| {
                shared
                    .world()
                    .with_state(|st| st.close_sockets_of_core(self, core));
                // Its thread is gone, and its thread-locals with it.
                shared.buggify.drop_core_locals(tag, core);
            });
        }
    }

    /// Starts core `core` of the process again after
    /// [`stop_core`](Self::stop_core). It comes back empty: nothing runs on
    /// it until a task spawns work there with [`spawn_on_core`]. The start is
    /// recorded in the trace as [`Event::CoreStart`](crate::Event).
    ///
    /// Does nothing if the process is down or the core is not stopped.
    ///
    /// # Panics
    ///
    /// Panics when called outside the simulation of the process, or if the
    /// process has no core `core`.
    pub fn start_core(self, core: usize) {
        context::with(|shared| {
            let started = {
                let mut cluster = shared.cluster.borrow_mut();
                let state = cluster.process_mut(self);
                check_core(self, state.cores, core);
                state.alive && state.stopped_cores.remove(&core)
            };
            if started {
                shared.record(Event::CoreStart {
                    process: self,
                    core,
                });
            }
        });
    }

    /// Whether core `core` of the process was stopped with
    /// [`stop_core`](Self::stop_core) and has not started since.
    ///
    /// # Panics
    ///
    /// Panics when called outside the simulation of the process, or if the
    /// process has no core `core`.
    #[must_use]
    pub fn is_core_stopped(self, core: usize) -> bool {
        context::with(|shared| {
            let cluster = shared.cluster.borrow();
            let state = cluster.process(self);
            check_core(self, state.cores, core);
            state.stopped_cores.contains(&core)
        })
    }
}

/// Configures a process before it starts.
///
/// ```
/// use compio_sim::process;
///
/// let mut sim = compio_sim::Builder::new().build().unwrap();
/// sim.block_on(async {
///     let p = process::Builder::new("server").cores(4).spawn(|| async {
///         for core in 1..4 {
///             process::spawn_on_core(core, async move {
///                 assert_eq!(compio_sim::core_index(), Some(core));
///             })
///             .detach();
///         }
///     });
///     assert_eq!(p.cores(), 4);
/// })
/// .unwrap();
/// ```
#[derive(Debug, Clone)]
#[must_use = "a builder does nothing until `spawn` is called"]
pub struct Builder {
    name: String,
    machine: Option<Machine>,
    cores: usize,
    role: Role,
}

impl Builder {
    /// A process named `name`, with one core, on a machine of its own. An
    /// empty name becomes `process-<number>`. The trace keeps the name
    /// ([`Trace::process_name`](crate::Trace::process_name)).
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            machine: None,
            cores: 1,
            role: Role::Server,
        }
    }

    /// Runs the process on `machine` instead of a machine of its own.
    pub fn machine(mut self, machine: Machine) -> Self {
        self.machine = Some(machine);
        self
    }

    /// Gives the process `cores` cores. Defaults to 1.
    ///
    /// # Panics
    ///
    /// Panics if `cores` is zero.
    pub fn cores(mut self, cores: usize) -> Self {
        assert!(cores > 0, "a process needs at least one core");
        self.cores = cores;
        self
    }

    /// Sets what the process is for. Defaults to [`Role::Server`].
    pub fn role(mut self, role: Role) -> Self {
        self.role = role;
        self
    }

    /// Starts the process, which runs `main` on core 0, and returns its
    /// handle.
    ///
    /// Without [`machine`](Self::machine), a machine named like the process is
    /// added to the first datacenter (created if there is none). If the
    /// machine is down, the process boots with it on the next
    /// [`machine::reboot`].
    ///
    /// `main` is called now, and again at every boot.
    pub fn spawn<F, Fut>(self, main: F) -> Process
    where
        F: Fn() -> Fut + 'static,
        Fut: Future<Output = ()> + 'static,
    {
        let machine = self.machine.unwrap_or_else(|| {
            let datacenter =
                context::with(|shared| shared.cluster.borrow_mut().default_datacenter());
            machine::add(self.name.clone(), datacenter)
        });
        let main: Main = Rc::new(move || Box::pin(main()));
        let (process, up) = context::with(|shared| {
            let mut cluster = shared.cluster.borrow_mut();
            let process = cluster.add_process(self.name, machine, main, self.cores);
            cluster.process_mut(process).role = self.role;
            (process, cluster.machine(machine).up)
        });
        context::with(|shared| {
            let name = shared.cluster.borrow().process(process).name.clone();
            shared.name_process(process, &name, machine);
        });
        if up {
            boot(process);
        }
        process
    }
}

/// The first process spawned with the name `name`, if any. Processes keep
/// their names while they are dead.
///
/// # Panics
///
/// Panics outside a simulation.
#[must_use]
pub fn by_name(name: &str) -> Option<Process> {
    context::with(|shared| shared.cluster.borrow().process_named(name))
}

/// Starts a process with one core that runs `main` on a machine of its own,
/// and returns its handle. See [`Builder`] for more.
pub fn spawn<F, Fut>(name: impl Into<String>, main: F) -> Process
where
    F: Fn() -> Fut + 'static,
    Fut: Future<Output = ()> + 'static,
{
    Builder::new(name).spawn(main)
}

/// Starts a process with one core that runs `main` on `machine`, and returns
/// its handle. See [`Builder`] for more.
pub fn spawn_on<F, Fut>(machine: Machine, name: impl Into<String>, main: F) -> Process
where
    F: Fn() -> Fut + 'static,
    Fut: Future<Output = ()> + 'static,
{
    Builder::new(name).machine(machine).spawn(main)
}

/// Spawns `future` on core `core` of the calling task's process, as part of
/// the same incarnation.
///
/// # Panics
///
/// Panics outside a process, if the process has no core `core`, or if that
/// core is stopped. [`try_spawn_on_core`] returns an error instead.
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
pub fn try_spawn_on_core<F: Future + 'static>(
    core: usize,
    future: F,
) -> Result<JoinHandle<F::Output>, SpawnError> {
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
            runtime.enter(|| runtime.with_tag(tag, || compio::runtime::spawn(future)))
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
fn check_core(process: Process, cores: usize, core: usize) {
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

/// Crashes `process`: drops every task it has on every core, and keeps it
/// down until [`restart`]. Does nothing if it is already down.
///
/// The tasks are dropped before any other task runs, including the calling
/// task if it belongs to `process`. Whoever awaits one of them gets
/// [`JoinError::Cancelled`].
pub fn kill(process: Process) {
    let killed = context::with(|shared| {
        let mut cluster = shared.cluster.borrow_mut();
        let state = cluster.process_mut(process);
        if !state.alive {
            return None;
        }
        state.alive = false;
        Some((
            state.runtimes.clone(),
            cluster::tag(process, state.incarnation),
        ))
    });
    if let Some((runtimes, tag)) = killed {
        for runtime in runtimes {
            runtime.cancel_tagged(tag);
        }
        // Its sockets and files close as the OS closes them.
        #[cfg(compio_sim)]
        context::with(|shared| shared.world().with_state(|st| st.close_owned_by(process)));
        // Callbacks still see its process-local state, which dies after them.
        lifecycle::emit_about(LifecycleEvent::ProcessKill(process), Some(tag));
        #[cfg(compio_sim)]
        context::with(|shared| shared.buggify.drop_locals(tag));
    }
}

/// Crashes `process` if it is up, then boots it again from its `main`.
///
/// If its machine is down, the process stays down until the machine reboots.
pub fn restart(process: Process) {
    kill(process);
    let up = context::with(|shared| {
        let cluster = shared.cluster.borrow();
        cluster.machine(cluster.process(process).machine).up
    });
    if up {
        boot(process);
    }
}

/// Whether `process` is up: booted and not killed since.
///
/// A process whose `main` returned is still up, with whatever tasks it left
/// running.
#[must_use]
pub fn is_alive(process: Process) -> bool {
    context::with(|shared| shared.cluster.borrow().process(process).alive)
}

/// The process the calling task belongs to, or `None` outside any process.
#[must_use]
pub fn current() -> Option<Process> {
    context::with(|_| ());
    cluster::process_of(Runtime::with_current(|rt| rt.current_tag()))
}

/// Boots a new incarnation of a process that is down.
pub(crate) fn boot(process: Process) {
    let (tag, main, runtime) = context::with(|shared| {
        let runtime = runtimes_of(shared, process).swap_remove(0);
        let mut cluster = shared.cluster.borrow_mut();
        let state = cluster.process_mut(process);
        debug_assert!(!state.alive);
        state.incarnation += 1;
        assert!(
            cluster::incarnation_fits(state.incarnation),
            "process restarted too often"
        );
        state.alive = true;
        // A new incarnation boots with every core.
        state.stopped_cores.clear();
        (
            cluster::tag(process, state.incarnation),
            state.main.clone(),
            runtime,
        )
    });

    context::with(|shared| {
        shared.as_active(Some((process, 0)), || {
            runtime.enter(|| boot_on(&runtime, tag, main))
        })
    });
    lifecycle::emit_about(LifecycleEvent::ProcessBoot(process), Some(tag));
}

fn boot_on(rt: &Runtime, tag: TaskTag, main: Main) {
    let task = rt.with_tag(tag, || compio::runtime::spawn(main()));
    // The watcher belongs to no process, so that it outlives a crash.
    rt.with_tag(TaskTag::NONE, || {
        compio::runtime::spawn(async move {
            if let Err(JoinError::Panicked(payload)) = task.await {
                context::with(|shared| shared.fail(payload));
            }
        })
    })
    .detach();
}

/// The runtimes of the cores of `process`, built at its first boot.
fn runtimes_of(shared: &Shared, process: Process) -> Vec<Runtime> {
    let cores = {
        let cluster = shared.cluster.borrow();
        let state = cluster.process(process);
        if !state.runtimes.is_empty() {
            return state.runtimes.clone();
        }
        state.cores
    };
    let traced = shared.is_tracing();
    let runtimes: Vec<_> = (0..cores)
        .map(|core| {
            let mut builder = RuntimeBuilder::new();
            // One poll per tick, so that the run loop can interleave cores
            // and processes at every await.
            builder.clock(shared.clock.clone()).event_interval(1);
            let runtime = traced.then_some(Some((process, core)));
            if let Some(factory) = shared.scheduling.factory(runtime) {
                builder.scheduler(factory);
            }
            builder
                .build()
                .expect("compio-sim: cannot build the runtime of a process")
        })
        .collect();
    shared
        .cluster
        .borrow_mut()
        .set_runtimes(process, runtimes.clone());
    runtimes
}

/// The first panic of a process, kept for the simulation to resume.
pub(crate) type Panic = Box<dyn Any + Send>;

/// What a process is for, which decides the faults it suffers.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Role {
    /// Part of the system under test: fault workloads may kill it.
    #[default]
    Server,
    /// Drives or checks the system, as a [`Sim::client`](crate::Sim::client)
    /// does: fault workloads never kill it, though network faults still
    /// reach its machine.
    Tester,
}

/// The [`Role`] of `process`.
///
/// # Panics
///
/// Panics when called outside the simulation of the process.
#[must_use]
pub fn role(process: Process) -> Role {
    context::with(|shared| shared.cluster.borrow().process(process).role)
}
