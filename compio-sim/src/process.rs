//! Simulated processes: groups of tasks that crash and restart together.
//!
//! A process runs a `main` future, made by a factory so that it can boot
//! again after a crash. Every task it spawns, at any depth, belongs to the
//! process. [`kill`] drops all of them at once, wherever they wait, as if the
//! process had crashed; [`restart`] then boots a fresh incarnation.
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
//! A panic in a process fails the whole simulation, like a panic of the
//! future given to [`Sim::block_on`](crate::Sim::block_on).
//!
//! The functions panic when called outside a simulation.

use std::{any::Any, fmt, future::Future, pin::Pin, rc::Rc};

use compio::runtime::{JoinError, Runtime, TaskTag};

use crate::context;

/// Bits of a task tag that hold the incarnation of a process.
const INCARNATION_BITS: u32 = 24;

type Main = Rc<dyn Fn() -> Pin<Box<dyn Future<Output = ()>>>>;

/// A simulated process.
///
/// A handle that stays valid across crashes and restarts. Handles of one
/// simulation are numbered from 0 in the order the processes were spawned.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Process(u32);

impl Process {
    /// The number of this process within its simulation.
    pub fn id(self) -> u32 {
        self.0
    }

    fn tag(self, incarnation: u32) -> TaskTag {
        TaskTag(((u64::from(self.0) + 1) << INCARNATION_BITS) | u64::from(incarnation))
    }

    fn from_tag(tag: TaskTag) -> Option<Self> {
        let id = (tag.0 >> INCARNATION_BITS).checked_sub(1)?;
        u32::try_from(id).ok().map(Self)
    }
}

/// The processes of one simulation.
#[derive(Default)]
pub(crate) struct Table {
    processes: Vec<State>,
}

struct State {
    name: String,
    main: Main,
    /// Starts at 1 with the first boot. Together with the process number it
    /// makes a tag that is never reused.
    incarnation: u32,
    alive: bool,
}

impl fmt::Debug for Table {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_list()
            .entries(
                self.processes
                    .iter()
                    .map(|p| (&p.name, p.incarnation, p.alive)),
            )
            .finish()
    }
}

/// Starts a process that runs `main`, and returns its handle.
///
/// `main` is called now, and again by every [`restart`].
pub fn spawn<F, Fut>(name: impl Into<String>, main: F) -> Process
where
    F: Fn() -> Fut + 'static,
    Fut: Future<Output = ()> + 'static,
{
    let main: Main = Rc::new(move || Box::pin(main()));
    let process = context::with(|shared| {
        let mut table = shared.processes.borrow_mut();
        let id = u32::try_from(table.processes.len()).expect("too many processes");
        table.processes.push(State {
            name: name.into(),
            main,
            incarnation: 0,
            alive: false,
        });
        Process(id)
    });
    boot(process);
    process
}

/// Crashes `process`: drops every task it has, and keeps it down until
/// [`restart`]. Does nothing if it is already down.
///
/// The tasks are dropped before any other task runs, including the calling
/// task if it belongs to `process`. Whoever awaits one of them gets
/// [`JoinError::Cancelled`].
pub fn kill(process: Process) {
    let tag = context::with(|shared| {
        let mut table = shared.processes.borrow_mut();
        let state = &mut table.processes[process.0 as usize];
        if !state.alive {
            return None;
        }
        state.alive = false;
        Some(process.tag(state.incarnation))
    });
    if let Some(tag) = tag {
        Runtime::with_current(|rt| rt.cancel_tagged(tag));
    }
}

/// Crashes `process` if it is up, then boots it again from its `main`.
pub fn restart(process: Process) {
    kill(process);
    boot(process);
}

/// Whether `process` is up: spawned and not killed since.
///
/// A process whose `main` returned is still up, with whatever tasks it left
/// running.
pub fn is_alive(process: Process) -> bool {
    context::with(|shared| shared.processes.borrow().processes[process.0 as usize].alive)
}

/// The process the calling task belongs to, or `None` outside any process.
pub fn current() -> Option<Process> {
    context::with(|_| ());
    Process::from_tag(Runtime::with_current(|rt| rt.current_tag()))
}

fn boot(process: Process) {
    let (tag, main) = context::with(|shared| {
        let mut table = shared.processes.borrow_mut();
        let state = &mut table.processes[process.0 as usize];
        state.incarnation += 1;
        assert!(
            state.incarnation < 1 << INCARNATION_BITS,
            "process restarted too often"
        );
        state.alive = true;
        (process.tag(state.incarnation), state.main.clone())
    });

    Runtime::with_current(|rt| {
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
    });
}

/// Keeps the first panic of a process, for the simulation to resume.
pub(crate) type Panic = Box<dyn Any + Send>;
