//! Starting processes: [`Builder`] and the shortcuts around it.

use std::future::Future;
use std::panic::Location;
use std::rc::Rc;

use crate::cluster::Main;
use crate::context;
use crate::machine::{self, Machine};

use super::Process;
use super::Role;
use super::boot;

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
    /// `main` is called now, and again at every boot. Divergence reports name
    /// the caller as where the main task of each incarnation was spawned.
    #[track_caller]
    pub fn spawn<F, Fut>(self, main: F) -> Process
    where
        F: Fn() -> Fut + 'static,
        Fut: Future<Output = ()> + 'static,
    {
        self.spawn_from(main, Location::caller())
    }

    /// [`spawn`](Self::spawn), naming `site` as where the main task was
    /// spawned, for callers that cannot pass `#[track_caller]` through.
    pub(crate) fn spawn_from<F, Fut>(self, main: F, site: &'static Location<'static>) -> Process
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
            let state = cluster.process_mut(process);
            state.role = self.role;
            state.spawned_at = Some(site);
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
#[track_caller]
pub fn spawn<F, Fut>(name: impl Into<String>, main: F) -> Process
where
    F: Fn() -> Fut + 'static,
    Fut: Future<Output = ()> + 'static,
{
    Builder::new(name).spawn(main)
}

/// Starts a process with one core that runs `main` on `machine`, and returns
/// its handle. See [`Builder`] for more.
#[track_caller]
pub fn spawn_on<F, Fut>(machine: Machine, name: impl Into<String>, main: F) -> Process
where
    F: Fn() -> Fut + 'static,
    Fut: Future<Output = ()> + 'static,
{
    Builder::new(name).machine(machine).spawn(main)
}
