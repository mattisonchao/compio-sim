//! [`Shared`], the state of one simulation that code inside it can reach.

use std::cell::{Cell, RefCell};
use std::panic::Location;
#[cfg(compio_sim)]
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use crate::Scheduling;
use crate::clock::VirtualClock;
use crate::cluster::Cluster;
use crate::escape::{Escape, Escapes};
use crate::process::Panic;
#[cfg(compio_sim)]
use crate::process::Process;
use crate::rand::Rng;
use crate::trace::{Actor, Event, Origin, Stream, Trace};

use super::Active;

/// State of one simulation that code inside it can reach.
#[derive(Debug)]
pub(crate) struct Shared {
    pub(crate) seed: u64,
    pub(crate) clock: Arc<VirtualClock>,
    // One generator per stream, indexed by `Stream::index`.
    streams: RefCell<[Rng; Stream::ALL.len()]>,
    // The bytes handed to code that asks the OS for randomness (`getrandom`
    // and friends), from a stream of its own.
    entropy: RefCell<Rng>,
    // The bytes handed out while the simulation is being built (the thread's
    // hash keys, for one), from another stream and not recorded: a second
    // simulation on the same thread finds them made already.
    setup_entropy: RefCell<Rng>,
    in_setup: Cell<bool>,
    trace: RefCell<Trace>,
    // What the wall clock reads when the simulation starts, since the Unix
    // epoch.
    wall_epoch: Cell<Duration>,
    escapes: RefCell<Escapes>,
    // The first escape, when escapes fail the run.
    escaped: RefCell<Option<Escape>>,
    // The calls already warned about, when escapes only warn.
    warned: RefCell<Vec<&'static str>>,
    // The `buggify!` failpoints the test forced.
    pub(crate) forces: crate::buggify::Forces,
    #[cfg(compio_sim)]
    pub(crate) buggify: crate::buggify::State,
    // The barriers the test registered.
    #[cfg(compio_sim)]
    pub(crate) barriers: RefCell<crate::barrier::Registry>,
    #[cfg(compio_sim)]
    world: RefCell<std::rc::Weak<crate::world::World>>,
    pub(crate) cluster: RefCell<Cluster>,
    pub(crate) scheduling: Scheduling,
    // The process whose runtime the run loop is driving, if any.
    active: Cell<Active>,
    // The first panic of a process, until the simulation resumes it.
    panic: RefCell<Option<Panic>>,
    pub(crate) callbacks: RefCell<crate::lifecycle::Callbacks>,
    pub(crate) clients: RefCell<crate::host::Clients>,
    // The runtime of the code outside any process, while the simulation runs.
    root: RefCell<Option<compio::runtime::Runtime>>,
    // The incarnation whose process-local values a lifecycle callback sees.
    #[cfg_attr(not(compio_sim), allow(dead_code))]
    locals_tag: Cell<Option<compio::runtime::TaskTag>>,
    // What `sometimes!` and `always!` recorded in this run.
    pub(crate) coverage: RefCell<crate::coverage::Report>,
    // How far each machine's wall clock is off, in nanoseconds.
    pub(crate) clock_skews: RefCell<std::collections::BTreeMap<crate::machine::Machine, i64>>,
    // How busy-waiting on the clock is treated; `None` leaves it alone.
    clock_spin: Cell<Option<crate::time::ClockSpin>>,
    // Clock reads since the last scheduler step.
    clock_reads: Cell<u64>,
    // A read past the threshold moved virtual time in this step.
    clock_spun: Cell<bool>,
    // The reads of the step that went past the limit, which fails the run.
    clock_spin_failed: Cell<Option<u64>>,
    // Under the determinism check: wakes and polls go into the trace, and
    // each event keeps where it came from.
    tracing: Cell<bool>,
    // What is running now, for the origin of the events it records.
    actor: Cell<Actor>,
    // The call site a task spawned now is named after in reports, in place
    // of the spawn inside compio-sim; see `spawning_at`.
    spawn_site: Cell<Option<&'static Location<'static>>>,
}

impl Shared {
    pub(crate) fn new(seed: u64, clock: Arc<VirtualClock>, scheduling: Scheduling) -> Self {
        #[cfg(all(compio_sim, target_os = "linux"))]
        crate::interpose::self_test();
        Self {
            seed,
            clock,
            streams: RefCell::new(Stream::ALL.map(|s| Rng::new(seed ^ s.salt()))),
            entropy: RefCell::new(Rng::new(seed ^ ENTROPY_STREAM)),
            setup_entropy: RefCell::new(setup_entropy(seed)),
            in_setup: Cell::new(false),
            trace: RefCell::new(Trace::default()),
            wall_epoch: Cell::new(DEFAULT_WALL_EPOCH),
            escapes: RefCell::new(Escapes::default()),
            escaped: RefCell::new(None),
            warned: RefCell::new(Vec::new()),
            forces: crate::buggify::Forces::default(),
            #[cfg(compio_sim)]
            buggify: crate::buggify::State::new(seed),
            #[cfg(compio_sim)]
            barriers: RefCell::default(),
            #[cfg(compio_sim)]
            world: RefCell::new(std::rc::Weak::new()),
            cluster: RefCell::default(),
            scheduling,
            active: Cell::new(None),
            panic: RefCell::default(),
            callbacks: RefCell::default(),
            clients: RefCell::default(),
            root: RefCell::default(),
            locals_tag: Cell::new(None),
            coverage: RefCell::default(),
            clock_skews: RefCell::default(),
            clock_spin: Cell::new(Some(crate::time::ClockSpin::default())),
            clock_reads: Cell::new(0),
            clock_spun: Cell::new(false),
            clock_spin_failed: Cell::new(None),
            tracing: Cell::new(false),
            actor: Cell::new(Actor::RunLoop),
            spawn_site: Cell::new(None),
        }
    }

    /// Draws from `stream` and records the draw.
    pub(crate) fn draw(&self, stream: Stream) -> u64 {
        self.draw_at(stream, None)
    }

    /// Draws from `stream` and records the draw, made at `site` if known.
    pub(crate) fn draw_at(&self, stream: Stream, site: Option<&'static Location<'static>>) -> u64 {
        let value = self.streams.borrow_mut()[stream.index()].next_u64();
        self.record_at(Event::Random { stream, value }, site);
        value
    }

    /// Fills `buf` from the entropy stream, for code that asks the OS for
    /// random bytes, and records how many were taken.
    #[cfg_attr(not(all(compio_sim, target_os = "linux")), allow(dead_code))]
    pub(crate) fn fill_entropy(&self, buf: &mut [u8]) {
        let setup = self.in_setup.get();
        let mut rng = if setup {
            self.setup_entropy.borrow_mut()
        } else {
            self.entropy.borrow_mut()
        };
        for chunk in buf.chunks_mut(8) {
            let bytes = rng.next_u64().to_le_bytes();
            chunk.copy_from_slice(&bytes[..chunk.len()]);
        }
        drop(rng);
        if !setup {
            self.record(Event::Entropy {
                len: buf.len() as u64,
            });
        }
    }

    /// Marks the simulation as being built, or built.
    pub(crate) fn set_in_setup(&self, setup: bool) {
        self.in_setup.set(setup);
    }

    /// What the wall clock read when the simulation started, since the Unix
    /// epoch.
    #[cfg_attr(not(all(compio_sim, target_os = "linux")), allow(dead_code))]
    pub(crate) fn wall_epoch(&self) -> Duration {
        self.wall_epoch.get()
    }

    pub(crate) fn set_wall_epoch(&self, epoch: Duration) {
        self.wall_epoch.set(epoch);
    }

    pub(crate) fn set_escapes(&self, escapes: Escapes) {
        *self.escapes.borrow_mut() = escapes;
    }

    /// Decides what an escaping `call` does: `true` lets it reach the
    /// kernel. `report` builds the escape and is called only when it is
    /// reported.
    #[cfg_attr(not(all(compio_sim, target_os = "linux")), allow(dead_code))]
    pub(crate) fn escape(&self, call: &'static str, report: impl FnOnce() -> Escape) -> bool {
        let escapes = self.escapes.borrow();
        if escapes.allows(call) {
            return true;
        }
        if escapes.warns() {
            let mut warned = self.warned.borrow_mut();
            if !warned.contains(&call) {
                warned.push(call);
                eprintln!("compio-sim: warning: {}", report());
            }
            return true;
        }
        let mut escaped = self.escaped.borrow_mut();
        if escaped.is_none() {
            let escape = report();
            eprintln!("compio-sim: {escape}");
            *escaped = Some(escape);
        }
        false
    }

    /// The first escape that failed the run, if any.
    pub(crate) fn take_escape(&self) -> Option<Escape> {
        self.escaped.borrow_mut().take()
    }

    /// A uniform value in `0..n` from `stream`.
    pub(crate) fn below(&self, stream: Stream, n: u64) -> u64 {
        crate::rand::below_with(n, || self.draw(stream))
    }

    pub(crate) fn advance(&self, by: Duration) {
        let to = self.clock.advance(by);
        self.record(Event::Advance { to });
    }

    pub(crate) fn set_clock_spin(&self, spin: Option<crate::time::ClockSpin>) {
        self.clock_spin.set(spin);
    }

    /// Counts a read of the interposed clock. Past the spin threshold the
    /// read moves virtual time by the spin step; past the limit it fails
    /// (`Err`), and so does the run.
    #[cfg(all(compio_sim, target_os = "linux"))]
    pub(crate) fn read_clock(&self) -> Result<(), ()> {
        let Some(spin) = self.clock_spin.get() else {
            return Ok(());
        };
        let reads = self.clock_reads.get().saturating_add(1);
        self.clock_reads.set(reads);
        if reads <= spin.threshold {
            return Ok(());
        }
        // Recorded once, at the next step: one event, not one per read.
        self.clock.advance(spin.step);
        self.clock_spun.set(true);
        if spin.limit.is_some_and(|limit| reads > limit) {
            if self.clock_spin_failed.get().is_none() {
                eprintln!(
                    "compio-sim: the clock was read {reads} times in one scheduler step: code \
                     busy-waits on the clock; failing the run"
                );
                self.clock_spin_failed.set(Some(reads));
            }
            return Err(());
        }
        Ok(())
    }

    /// A scheduler step begins: clock reads count from zero again. Time a
    /// spin moved in the step that ended goes into the trace as one advance.
    pub(crate) fn step_clock_reads(&self) {
        self.clock_reads.set(0);
        if self.clock_spun.replace(false) {
            self.record(Event::Advance {
                to: self.clock.elapsed(),
            });
        }
    }

    /// The clock reads of the step that failed the run by spinning, if one
    /// did.
    pub(crate) fn take_clock_spin_failure(&self) -> Option<u64> {
        self.clock_spin_failed.take()
    }

    pub(crate) fn record(&self, event: Event) {
        self.record_at(event, None);
    }

    /// Records `event`, made at `site` if known. Under the determinism
    /// check the trace keeps what was running and the site, for the
    /// divergence report.
    pub(crate) fn record_at(&self, event: Event, site: Option<&'static Location<'static>>) {
        self.record_with(event, site, None);
    }

    fn record_with(
        &self,
        event: Event,
        site: Option<&'static Location<'static>>,
        spawned: Option<&'static Location<'static>>,
    ) {
        let mut trace = self.trace.borrow_mut();
        if self.tracing.get() {
            let actor = self.actor.get();
            trace.push_with(
                event,
                Origin {
                    actor,
                    site,
                    spawned,
                },
            );
        } else {
            trace.push(event);
        }
    }

    /// Turns on the determinism check's tracing: wakes, polls and where
    /// each event came from.
    pub(crate) fn set_tracing(&self, tracing: bool) {
        self.tracing.set(tracing);
    }

    /// Whether wakes and polls go into the trace.
    pub(crate) fn is_tracing(&self) -> bool {
        self.tracing.get()
    }

    /// Records the wake or poll `event` of a task spawned at `spawned`, if
    /// known; see [`Origin::spawned`].
    pub(crate) fn record_task(&self, event: Event, spawned: Option<&'static Location<'static>>) {
        self.record_with(event, None, spawned);
    }

    /// Runs `spawn`, which spawns one task, so that reports say the task was
    /// spawned at `site`: a call site of the user's, rather than the spawn
    /// inside compio-sim.
    pub(crate) fn spawning_at<R>(
        &self,
        site: &'static Location<'static>,
        spawn: impl FnOnce() -> R,
    ) -> R {
        let outer = self.spawn_site.replace(Some(site));
        let spawned = spawn();
        self.spawn_site.set(outer);
        spawned
    }

    /// The site set by [`spawning_at`](Self::spawning_at) for the task being
    /// spawned, if any.
    #[cfg(compio_sim)]
    pub(crate) fn spawn_site(&self) -> Option<&'static Location<'static>> {
        self.spawn_site.get()
    }

    /// Makes `actor` the one running, for the origin of later events.
    pub(crate) fn set_actor(&self, actor: Actor) {
        self.actor.set(actor);
    }

    /// Lets the trace show `machine` by its name.
    pub(crate) fn name_machine(&self, machine: crate::machine::Machine, name: &str) {
        self.trace.borrow_mut().name_machine(machine, name);
    }

    /// Lets the trace show `process`, on `machine`, by its name.
    pub(crate) fn name_process(
        &self,
        process: crate::process::Process,
        name: &str,
        machine: crate::machine::Machine,
    ) {
        self.trace.borrow_mut().name_process(process, name, machine);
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

    /// The world, if the simulation still has one, without panicking.
    #[cfg(all(compio_sim, target_os = "linux"))]
    pub(crate) fn try_world(&self) -> Option<Rc<crate::world::World>> {
        self.world.try_borrow().ok()?.upgrade()
    }

    /// The process whose runtime is being driven: what it does, from polling
    /// tasks to completing ops in its driver, is that process's doing.
    #[cfg(compio_sim)]
    pub(crate) fn active(&self) -> Option<Process> {
        self.active.get().map(|(process, _)| process)
    }

    /// The core of the active process that is being driven.
    pub(crate) fn active_core(&self) -> Option<usize> {
        self.active.get().map(|(_, core)| core)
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
    /// Makes `root` the runtime of the code outside any process until the
    /// guard drops, which restores the one before.
    pub(crate) fn root_guard(&self, root: &compio::runtime::Runtime) -> RootGuard<'_> {
        let previous = self.root.replace(Some(root.clone()));
        RootGuard {
            shared: self,
            previous,
        }
    }

    /// Runs `f` outside any process: on the root runtime, if the simulation
    /// runs, with no tag and no active process.
    /// The incarnation whose `process_local!` values code sees instead of its
    /// own, while a lifecycle callback about it runs.
    #[cfg_attr(not(compio_sim), allow(dead_code))]
    pub(crate) fn locals_tag(&self) -> Option<compio::runtime::TaskTag> {
        self.locals_tag.get()
    }

    /// Runs `f` with `tag` as the incarnation of `process_local!` values.
    pub(crate) fn with_locals_of<T>(
        &self,
        tag: Option<compio::runtime::TaskTag>,
        f: impl FnOnce() -> T,
    ) -> T {
        let previous = self.locals_tag.replace(tag);
        let result = f();
        self.locals_tag.set(previous);
        result
    }

    pub(crate) fn outside_processes<T>(&self, f: impl FnOnce() -> T) -> T {
        let root = self.root.borrow().clone();
        self.as_active(None, || match root {
            Some(rt) => rt.enter(|| rt.with_tag(compio::runtime::TaskTag::NONE, f)),
            None => f(),
        })
    }

    pub(crate) fn as_active<T>(&self, process: Active, f: impl FnOnce() -> T) -> T {
        struct Restore<'a>(&'a Cell<Active>, Active);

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

/// The wall clock of a simulation starts at 2025-01-01 00:00:00 UTC unless
/// set otherwise.
pub(crate) const DEFAULT_WALL_EPOCH: Duration = Duration::from_secs(1_735_689_600);

/// A salt that separates the entropy stream from the user's.
const ENTROPY_STREAM: u64 = 0x656e_7472_6f70_7931;
/// A salt for the entropy handed out while a simulation is built.
const SETUP_ENTROPY_STREAM: u64 = 0x7365_7475_705f_6531;

/// The entropy a simulation of `seed` hands out while it is built.
pub(crate) fn setup_entropy(seed: u64) -> Rng {
    Rng::new(seed ^ SETUP_ENTROPY_STREAM)
}

/// Restores the root runtime from before [`Shared::root_guard`].
pub(crate) struct RootGuard<'a> {
    shared: &'a Shared,
    previous: Option<compio::runtime::Runtime>,
}

impl Drop for RootGuard<'_> {
    fn drop(&mut self) {
        *self.shared.root.borrow_mut() = self.previous.take();
    }
}
