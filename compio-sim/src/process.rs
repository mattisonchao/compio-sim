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
    /// A process named `name`, with one core, on a machine of its own.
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
        if up {
            boot(process);
        }
        process
    }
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
/// Panics outside a process, or if the process has no core `core`.
pub fn spawn_on_core<F: Future + 'static>(core: usize, future: F) -> JoinHandle<F::Output> {
    let process = current().expect("compio-sim: spawn_on_core outside a process");
    let tag = Runtime::with_current(|rt| rt.current_tag());
    context::with(|shared| {
        let runtime = {
            let cluster = shared.cluster.borrow();
            let runtimes = &cluster.process(process).runtimes;
            assert!(
                core < runtimes.len(),
                "compio-sim: process {} has {} cores, not {}",
                process.0,
                runtimes.len(),
                core + 1
            );
            runtimes[core].clone()
        };
        shared.as_active(Some((process, core)), || {
            runtime.enter(|| runtime.with_tag(tag, || compio::runtime::spawn(future)))
        })
    })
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
    let runtimes: Vec<_> = (0..cores)
        .map(|_| {
            let mut builder = RuntimeBuilder::new();
            // One poll per tick, so that the run loop can interleave cores
            // and processes at every await.
            builder.clock(shared.clock.clone()).max_polls_per_tick(1);
            if let Some(factory) = shared.scheduling.factory() {
                builder.scheduler(factory);
            }
            builder
                .build()
                .expect("compio-sim: cannot build the runtime of a process")
        })
        .collect();
    shared.cluster.borrow_mut().process_mut(process).runtimes = runtimes.clone();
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
