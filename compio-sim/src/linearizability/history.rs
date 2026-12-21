//! The history clients record into: each operation with when it was invoked
//! and when it completed.

use std::cell::RefCell;
use std::fmt::{self, Debug};
use std::rc::Rc;
use std::time::Duration;

use crate::context;

/// One recorded operation.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Entry<O, R> {
    /// The client that invoked it, as the caller numbered it.
    pub client: u64,
    /// The operation.
    pub op: O,
    /// What it returned, or `None` while it is open.
    pub ret: Option<R>,
    /// Virtual time it was invoked.
    pub invoked: Duration,
    /// Virtual time it completed, or `None` while it is open.
    pub completed: Option<Duration>,
    // The order of the invocation and completion among every event of the
    // history; time alone cannot order events at the same instant.
    pub(super) invoke_seq: u64,
    pub(super) complete_seq: Option<u64>,
}

struct Inner<O, R> {
    next_seq: u64,
    entries: Vec<Option<Entry<O, R>>>,
}

/// The operations clients ran, with when each was invoked and completed.
///
/// Cloning gives another handle to the same history, so that every client
/// task can record into it.
pub struct History<O, R> {
    inner: Rc<RefCell<Inner<O, R>>>,
}

impl<O, R> Clone for History<O, R> {
    fn clone(&self) -> Self {
        Self {
            inner: self.inner.clone(),
        }
    }
}

impl<O, R> Default for History<O, R> {
    fn default() -> Self {
        Self::new()
    }
}

impl<O: Debug, R: Debug> Debug for History<O, R> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_list()
            .entries(self.inner.borrow().entries.iter().flatten())
            .finish()
    }
}

fn now() -> Duration {
    context::try_with(|shared| shared.clock.elapsed()).unwrap_or_default()
}

impl<O, R> History<O, R> {
    /// An empty history.
    #[must_use]
    pub fn new() -> Self {
        Self {
            inner: Rc::new(RefCell::new(Inner {
                next_seq: 0,
                entries: Vec::new(),
            })),
        }
    }

    /// Records that `client` invoked `op` now. Complete it through the
    /// returned [`Pending`]; dropping that leaves the operation open.
    pub fn invoke(&self, client: u64, op: O) -> Pending<O, R> {
        let mut inner = self.inner.borrow_mut();
        let seq = inner.next_seq;
        inner.next_seq += 1;
        inner.entries.push(Some(Entry {
            client,
            op,
            ret: None,
            invoked: now(),
            completed: None,
            invoke_seq: seq,
            complete_seq: None,
        }));
        Pending {
            history: self.clone(),
            index: inner.entries.len() - 1,
        }
    }

    /// The number of operations recorded.
    #[must_use]
    pub fn len(&self) -> usize {
        self.inner.borrow().entries.iter().flatten().count()
    }

    /// Whether no operation was recorded.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

impl<O: Clone, R: Clone> History<O, R> {
    /// The recorded operations, in the order they were invoked.
    #[must_use]
    pub fn entries(&self) -> Vec<Entry<O, R>> {
        self.inner
            .borrow()
            .entries
            .iter()
            .flatten()
            .cloned()
            .collect()
    }
}

/// An operation that was invoked and has not completed yet.
///
/// Dropping it leaves the operation open, which is right when its outcome is
/// unknown. Call [`fail`](Self::fail) when it surely had no effect.
#[must_use = "dropping it leaves the operation open"]
pub struct Pending<O, R> {
    history: History<O, R>,
    index: usize,
}

impl<O, R> Pending<O, R> {
    /// Records that the operation returned `ret` now.
    ///
    /// # Panics
    ///
    /// Only on a bug in compio-sim: the entry of a pending operation stays
    /// until it completes or fails, and both take the `Pending` by value.
    pub fn complete(self, ret: R) {
        let mut inner = self.history.inner.borrow_mut();
        let seq = inner.next_seq;
        inner.next_seq += 1;
        let entry = inner.entries[self.index]
            .as_mut()
            .expect("an operation completes once");
        entry.ret = Some(ret);
        entry.completed = Some(now());
        entry.complete_seq = Some(seq);
    }

    /// Removes the operation: it failed in a way that shows it had no effect,
    /// such as a refused connection.
    pub fn fail(self) {
        self.history.inner.borrow_mut().entries[self.index] = None;
    }
}
