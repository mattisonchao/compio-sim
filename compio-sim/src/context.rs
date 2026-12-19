//! The simulation running on this thread, for the free functions.

use std::{
    cell::{Cell, RefCell},
    rc::Rc,
    sync::Arc,
    time::Duration,
};

use crate::{
    Scheduling,
    clock::VirtualClock,
    cluster::Cluster,
    process::{Panic, Process},
    rand::Rng,
    trace::{Event, Trace},
};

/// State of one simulation that code inside it can reach.
#[derive(Debug)]
pub(crate) struct Shared {
    pub(crate) seed: u64,
    pub(crate) clock: Arc<VirtualClock>,
    rng: RefCell<Rng>,
    trace: RefCell<Trace>,
    #[cfg(compio_sim)]
    world: RefCell<std::rc::Weak<crate::world::World>>,
    pub(crate) cluster: RefCell<Cluster>,
    pub(crate) scheduling: Scheduling,
    // The process whose runtime the run loop is driving, if any.
    active: Cell<Option<Process>>,
    // The first panic of a process, until the simulation resumes it.
    panic: RefCell<Option<Panic>>,
}

impl Shared {
    pub(crate) fn new(seed: u64, clock: Arc<VirtualClock>, scheduling: Scheduling) -> Self {
        Self {
            seed,
            clock,
            rng: RefCell::new(Rng::new(seed)),
            trace: RefCell::new(Trace::default()),
            #[cfg(compio_sim)]
            world: RefCell::new(std::rc::Weak::new()),
            cluster: RefCell::default(),
            scheduling,
            active: Cell::new(None),
            panic: RefCell::default(),
        }
    }

    pub(crate) fn next_u64(&self) -> u64 {
        let value = self.rng.borrow_mut().next_u64();
        self.record(Event::Random { value });
        value
    }

    pub(crate) fn advance(&self, by: Duration) {
        let to = self.clock.advance(by);
        self.record(Event::Advance { to });
    }

    pub(crate) fn record(&self, event: Event) {
        self.trace.borrow_mut().push(event);
    }

    pub(crate) fn trace(&self) -> Trace {
        self.trace.borrow().clone()
    }

    #[cfg(compio_sim)]
    pub(crate) fn set_world(&self, world: &Rc<crate::world::World>) {
        *self.world.borrow_mut() = Rc::downgrade(world);
    }

    #[cfg(compio_sim)]
    pub(crate) fn world(&self) -> Rc<crate::world::World> {
        self.world
            .borrow()
            .upgrade()
            .expect("compio-sim: the simulation has no world")
    }

    /// The process whose runtime is being driven: what it does, from polling
    /// tasks to completing ops in its driver, is that process's doing.
    #[cfg(compio_sim)]
    pub(crate) fn active(&self) -> Option<Process> {
        self.active.get()
    }

    /// The host whose network and disk the active process uses: its machine,
    /// or the root host outside any process.
    #[cfg(compio_sim)]
    pub(crate) fn host(&self) -> crate::world::Host {
        self.active().map_or(crate::world::Host::ROOT, |process| {
            crate::world::Host::of(self.cluster.borrow().process(process).machine)
        })
    }

    /// Runs `f` on behalf of `process`.
    pub(crate) fn as_active<T>(&self, process: Option<Process>, f: impl FnOnce() -> T) -> T {
        struct Restore<'a>(&'a Cell<Option<Process>>, Option<Process>);

        impl Drop for Restore<'_> {
            fn drop(&mut self) {
                self.0.set(self.1);
            }
        }

        let _restore = Restore(&self.active, self.active.replace(process));
        f()
    }

    /// Records a panic that must fail the simulation; only the first is kept.
    pub(crate) fn fail(&self, payload: Panic) {
        self.panic.borrow_mut().get_or_insert(payload);
    }

    pub(crate) fn take_panic(&self) -> Option<Panic> {
        self.panic.borrow_mut().take()
    }
}

thread_local! {
    static CURRENT: RefCell<Option<Rc<Shared>>> = const { RefCell::new(None) };
}

/// Makes `shared` the current simulation until the guard is dropped, then
/// restores the previous one (simulations may nest).
pub(crate) fn enter(shared: Rc<Shared>) -> EnterGuard {
    let previous = CURRENT.with(|current| current.borrow_mut().replace(shared));
    EnterGuard { previous }
}

pub(crate) struct EnterGuard {
    previous: Option<Rc<Shared>>,
}

impl Drop for EnterGuard {
    fn drop(&mut self) {
        let previous = self.previous.take();
        CURRENT.with(|current| *current.borrow_mut() = previous);
    }
}

pub(crate) fn try_with<T>(f: impl FnOnce(&Shared) -> T) -> Option<T> {
    let shared = CURRENT.with(|current| current.borrow().clone())?;
    Some(f(&shared))
}

#[track_caller]
pub(crate) fn with<T>(f: impl FnOnce(&Shared) -> T) -> T {
    match try_with(f) {
        Some(value) => value,
        None => panic!("compio-sim: this function must be called inside a simulation"),
    }
}
