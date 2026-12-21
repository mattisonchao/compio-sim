//! Records the operations clients run against a system and checks that they
//! are linearizable.
//!
//! A [`History`] records each operation when a client invokes it and when it
//! completes. An operation that never completes (its client crashed, or gave
//! up on a timeout) stays open: it may have taken effect at any point after
//! it was invoked, or not at all. [`check`] then searches for an order of the
//! operations that respects real time (an operation that completed before
//! another was invoked comes first) and that a sequential [`Model`] accepts.
//!
//! [`check_kv`] does this for key-value histories, one key at a time, with
//! the [`Register`] model.
//!
//! ```
//! use compio_sim::linearizability::{History, KvOp, KvRet, check_kv};
//!
//! let history = History::new();
//! let write = history.invoke(1, KvOp::Write("x", 1));
//! let read = history.invoke(2, KvOp::Read("x"));
//! // The read overlaps the write, so it may see either value.
//! read.complete(KvRet::Read(Some(1)));
//! write.complete(KvRet::Write);
//! assert!(check_kv(&history).is_ok());
//!
//! // A read after the write completed must see it.
//! history.invoke(3, KvOp::Read("x")).complete(KvRet::Read(None));
//! assert!(check_kv(&history).is_err());
//! ```
//!
//! The search is the one of Wing and Gong, with the states already explored
//! remembered (as Lowe proposed), so it stays fast on the histories of a
//! simulated run: a few thousand operations, a handful concurrent at a time.

mod history;
mod kv;
mod search;

use std::fmt::Debug;
use std::hash::Hash;

use self::search::search;

pub use self::history::{Entry, History, Pending};
pub use self::kv::{KvOp, KvRet, Register, check_kv};

/// A sequential specification: the state of the object being checked.
///
/// `step` applies one operation to the state, returning every state it may
/// lead to when it returns `ret`. An empty result means the operation cannot
/// return `ret` from this state. For an open operation `ret` is `None`: any
/// result goes, and the operation may or may not have taken effect.
pub trait Model: Clone + Eq + Hash {
    /// An operation a client invokes.
    type Op: Debug;
    /// What an operation returns.
    type Ret: Debug;

    /// The states the model may be in after `op` returned `ret`.
    fn step(&self, op: &Self::Op, ret: Option<&Self::Ret>) -> Vec<Self>;
}

/// The operations of a history that no order explains.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("history is not linearizable{}:\n{}", key.as_ref().map(|k| format!(" for key {k}")).unwrap_or_default(), ops.join("\n"))]
#[non_exhaustive]
#[must_use]
pub struct Violation {
    /// The key whose operations failed the check, for [`check_kv`].
    pub key: Option<String>,
    /// The operations that were checked, one per line, in invocation order.
    pub ops: Vec<String>,
}

/// Checks that `history` is linearizable with respect to `model`, starting
/// from the state `initial`.
///
/// # Errors
///
/// Returns a [`Violation`] listing the operations when no order of them is
/// both consistent with real time and accepted by the model.
pub fn check<M>(initial: M, history: &[Entry<M::Op, M::Ret>]) -> Result<(), Violation>
where
    M: Model,
{
    let refs: Vec<_> = history.iter().collect();
    if search(initial, &refs) {
        Ok(())
    } else {
        Err(Violation {
            key: None,
            ops: describe(&refs),
        })
    }
}

fn describe<O: Debug, R: Debug>(entries: &[&Entry<O, R>]) -> Vec<String> {
    entries
        .iter()
        .map(|e| {
            let end = match (&e.ret, e.completed) {
                (Some(ret), Some(at)) => format!("{ret:?} at {at:?}"),
                _ => "open".to_owned(),
            };
            format!(
                "  client {} invoked {:?} at {:?} -> {end}",
                e.client, e.op, e.invoked
            )
        })
        .collect()
}

#[cfg(test)]
mod tests;
