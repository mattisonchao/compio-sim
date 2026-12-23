//! Barriers: pause the code under test at a named point, look at the
//! simulation, and resume it (`--cfg compio_sim` only).
//!
//! The code under test marks the point with
//! [`compio_sim_buggify::barrier`]. A test registers a [`Barrier`] of the
//! same name, waits for a task to reach it, checks what it wants while the
//! task is paused, and then resumes it, fails it or lets it go on after a
//! delay:
//!
//! ```
//! use std::cell::Cell;
//! use std::rc::Rc;
//! use std::time::Duration;
//!
//! use compio_sim::barrier::Barrier;
//!
//! let mut sim = compio_sim::Sim::new();
//! sim.block_on(async {
//!     let acked = Rc::new(Cell::new(false));
//!     let barrier = Barrier::new("before-ack");
//!     let writer = compio::runtime::spawn({
//!         let acked = acked.clone();
//!         async move {
//!             compio_sim_buggify::barrier("before-ack").await.unwrap();
//!             acked.set(true);
//!         }
//!     });
//!     let paused = barrier.wait().await;
//!     // The writer is stopped before its ack, however long we wait.
//!     compio::time::sleep(Duration::from_secs(1)).await;
//!     assert!(!acked.get());
//!     paused.resume();
//!     writer.await.unwrap();
//!     assert!(acked.get());
//! })
//! .unwrap();
//! ```
//!
//! Tasks reach a barrier, and `wait` hands them to the test, in the order
//! the seed's schedule runs them, so a test that pauses and resumes them
//! replays like any other. A `barrier` with no barrier of its name
//! registered goes on at once and changes nothing in the run.

use std::cell::RefCell;
use std::collections::{BTreeMap, VecDeque};
use std::fmt;
use std::future::poll_fn;
use std::io;
use std::rc::Rc;
use std::task::{Poll, Waker};
use std::time::Duration;

use crate::context::{self, Shared};
use crate::process::Process;

/// The barriers registered in a simulation, by name.
#[derive(Debug, Default)]
pub(crate) struct Registry {
    gates: BTreeMap<String, Rc<RefCell<Gate>>>,
}

/// One registered barrier: the tasks paused at it that the test has not
/// taken yet, and the tasks of the test waiting for one.
#[derive(Debug, Default)]
struct Gate {
    arrived: VecDeque<Rc<RefCell<Slot>>>,
    waiters: Vec<Waker>,
    reached: u64,
}

/// A paused task: its process, how the test resumes it, and its waker.
#[derive(Debug, Default)]
struct Slot {
    process: Option<Process>,
    resume: Option<Resume>,
    waker: Option<Waker>,
}

#[derive(Debug)]
enum Resume {
    Go,
    Fail(io::Error),
    After(Duration),
}

impl Slot {
    fn set(slot: &RefCell<Self>, resume: Resume) {
        let mut slot = slot.borrow_mut();
        if slot.resume.is_none() {
            slot.resume = Some(resume);
            if let Some(waker) = slot.waker.take() {
                waker.wake();
            }
        }
    }
}

/// A task reached the barrier `name`: pause it if one is registered.
pub(crate) fn arrive(shared: &Shared, name: &str) -> Option<compio_sim_buggify::hook::Paused> {
    let gate = shared.barriers.borrow().gates.get(name).cloned()?;
    let slot = Rc::new(RefCell::new(Slot {
        process: shared.active(),
        ..Slot::default()
    }));
    {
        let mut gate = gate.borrow_mut();
        gate.reached += 1;
        gate.arrived.push_back(slot.clone());
        // Every waiter tries for it; those that find none wait again.
        for waker in std::mem::take(&mut gate.waiters) {
            waker.wake();
        }
    }
    // A task that stops waiting (its process killed, its future dropped)
    // before the test takes it is no longer paused at the barrier.
    let gone = Gone {
        gate,
        slot: slot.clone(),
    };
    Some(Box::pin(async move {
        let _gone = gone;
        let resume = poll_fn(|cx| {
            let mut slot = slot.borrow_mut();
            match slot.resume.take() {
                Some(resume) => Poll::Ready(resume),
                None => {
                    slot.waker = Some(cx.waker().clone());
                    Poll::Pending
                }
            }
        })
        .await;
        match resume {
            Resume::Go => Ok(()),
            Resume::Fail(e) => Err(e),
            Resume::After(delay) => {
                compio::time::sleep(delay).await;
                Ok(())
            }
        }
    }))
}

/// Takes a paused task off its barrier when it stops waiting there, so
/// that [`Barrier::wait`] never hands it out.
struct Gone {
    gate: Rc<RefCell<Gate>>,
    slot: Rc<RefCell<Slot>>,
}

impl Drop for Gone {
    fn drop(&mut self) {
        if let Ok(mut gate) = self.gate.try_borrow_mut() {
            gate.arrived.retain(|s| !Rc::ptr_eq(s, &self.slot));
        }
    }
}

/// A barrier registered by a test: tasks that reach
/// [`compio_sim_buggify::barrier`] with its name pause there until the test
/// resumes them. Dropping it unregisters it and resumes the tasks paused
/// at it that [`wait`](Self::wait) has not handed out.
pub struct Barrier {
    name: String,
    gate: Rc<RefCell<Gate>>,
}

impl Barrier {
    /// Registers the barrier `name` in the current simulation.
    ///
    /// # Panics
    ///
    /// Panics outside a simulation, or if a barrier of that name is
    /// registered already.
    #[must_use]
    pub fn new(name: &str) -> Self {
        let gate = Rc::new(RefCell::new(Gate::default()));
        context::with(|shared| {
            let mut registry = shared.barriers.borrow_mut();
            assert!(
                !registry.gates.contains_key(name),
                "compio-sim: the barrier {name:?} is registered already"
            );
            registry.gates.insert(name.to_owned(), gate.clone());
        });
        Self {
            name: name.to_owned(),
            gate,
        }
    }

    /// The name of the barrier.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// How many times a task reached the barrier since it was registered.
    #[must_use]
    pub fn reached(&self) -> u64 {
        self.gate.borrow().reached
    }

    /// Waits for the next task paused at the barrier, in the order they
    /// reached it, and hands it to the test.
    pub async fn wait(&self) -> Paused {
        poll_fn(|cx| {
            let mut gate = self.gate.borrow_mut();
            match gate.arrived.pop_front() {
                Some(slot) => Poll::Ready(Paused { slot }),
                None => {
                    if !gate.waiters.iter().any(|w| w.will_wake(cx.waker())) {
                        gate.waiters.push(cx.waker().clone());
                    }
                    Poll::Pending
                }
            }
        })
        .await
    }
}

impl Drop for Barrier {
    fn drop(&mut self) {
        let _ = context::try_with(|shared| {
            let mut registry = shared.barriers.borrow_mut();
            if registry
                .gates
                .get(&self.name)
                .is_some_and(|gate| Rc::ptr_eq(gate, &self.gate))
            {
                registry.gates.remove(&self.name);
            }
        });
        let arrived = std::mem::take(&mut self.gate.borrow_mut().arrived);
        for slot in arrived {
            Slot::set(&slot, Resume::Go);
        }
    }
}

impl fmt::Debug for Barrier {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let gate = self.gate.borrow();
        f.debug_struct("Barrier")
            .field("name", &self.name)
            .field("reached", &gate.reached)
            .field("waiting", &gate.arrived.len())
            .finish()
    }
}

/// A task paused at a [`Barrier`], until the test lets it go on. Dropping
/// it resumes the task.
#[must_use = "dropping a paused task resumes it"]
#[derive(Debug)]
pub struct Paused {
    slot: Rc<RefCell<Slot>>,
}

impl Paused {
    /// The process of the paused task; `None` for the code outside any
    /// process.
    #[must_use]
    pub fn process(&self) -> Option<Process> {
        self.slot.borrow().process
    }

    /// Lets the task go on: its `barrier` returns `Ok(())`.
    pub fn resume(self) {
        Slot::set(&self.slot, Resume::Go);
    }

    /// Fails the task: its `barrier` returns `error`.
    pub fn fail(self, error: io::Error) {
        Slot::set(&self.slot, Resume::Fail(error));
    }

    /// Lets the task go on after `delay` of virtual time, without the test
    /// waiting for it.
    pub fn resume_after(self, delay: Duration) {
        Slot::set(&self.slot, Resume::After(delay));
    }
}

impl Drop for Paused {
    fn drop(&mut self) {
        Slot::set(&self.slot, Resume::Go);
    }
}
