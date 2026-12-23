//! The ops waiting on one direction of a socket: accepts on a listener,
//! reads or writes on a stream, receives on a datagram socket.
//!
//! Any number of ops may wait at once, as several tasks may share one
//! socket. When the socket becomes ready every waiter is woken, in the order
//! they started waiting, and each polls again: those that find nothing left
//! wait on. An op leaves the list only when it completes or is cancelled, so
//! the cancel of an op that was woken but not yet polled again still finds
//! the socket it waited on.

use std::collections::hash_map::Entry;
use std::task::Waker;

use compio::driver::sim::{OpCx, OpId, SimHandle};

use super::{Socket, SocketState};
use crate::world::{Object, State};

#[derive(Default)]
pub(super) struct Waiters(Vec<(OpId, Waker)>);

impl Waiters {
    /// The op of `cx` waits until [`wake_all`](Self::wake_all). Polled
    /// again, it keeps its place and takes the newer waker.
    pub(super) fn wait(&mut self, cx: &OpCx<'_>) {
        let id = cx.id();
        let waker = cx.waker().clone();
        match self.0.iter_mut().find(|(op, _)| *op == id) {
            Some((_, w)) => *w = waker,
            None => self.0.push((id, waker)),
        }
    }

    /// Wakes every waiting op. They stay in the list until they complete
    /// or are cancelled.
    pub(super) fn wake_all(&self) {
        for (_, waker) in &self.0 {
            waker.wake_by_ref();
        }
    }

    /// `op` no longer waits. Returns whether it did.
    pub(super) fn remove(&mut self, op: OpId) -> bool {
        let before = self.0.len();
        self.0.retain(|(id, _)| *id != op);
        self.0.len() != before
    }
}

impl SocketState {
    /// The waiter lists of the state: accepts, reads and writes.
    fn waiters_mut(&mut self) -> impl Iterator<Item = &mut Waiters> {
        let lists = match self {
            SocketState::Listening { accepts, .. } => [Some(accepts), None],
            SocketState::Stream(s) => [Some(&mut s.readers), Some(&mut s.writers)],
            SocketState::Dgram(d) => [Some(&mut d.readers), None],
            SocketState::Idle | SocketState::Connecting { .. } => [None, None],
        };
        lists.into_iter().flatten()
    }
}

/// `op` returned pending on socket `h`, so it may wait in one of its lists.
pub(super) fn note(st: &mut State, h: SimHandle, op: OpId) {
    let net = &mut st.net;
    match net.waiting.entry(op) {
        Entry::Vacant(slot) => {
            slot.insert(h);
        }
        Entry::Occupied(first) if *first.get() != h && !net.waiting_more.contains(&(op, h)) => {
            net.waiting_more.push((op, h));
        }
        Entry::Occupied(_) => {}
    }
}

/// `op` on socket `h` completed: it waits no more.
pub(super) fn done(st: &mut State, h: SimHandle, op: OpId) {
    let mut noted = false;
    if let Some(first) = st.net.waiting.remove(&op) {
        if first == h {
            noted = true;
        } else {
            st.net.waiting.insert(op, first);
        }
    }
    if !st.net.waiting_more.is_empty() {
        let before = st.net.waiting_more.len();
        st.net.waiting_more.retain(|w| *w != (op, h));
        noted |= st.net.waiting_more.len() != before;
    }
    // Only a socket `note` recorded for `op` can hold it in a list: an op
    // that completed without ever waiting there leaves none to clean.
    if !noted {
        return;
    }
    if let Some(Object::Socket(socket)) = st.objects.find_mut(&h) {
        for waiters in socket.state.waiters_mut() {
            waiters.remove(op);
        }
    }
}

/// `op` was cancelled: it leaves every socket it waited on. Returns the
/// listener it waited to accept on, if any.
///
/// Only the sockets [`note`] recorded for `op` can hold it, so only they
/// are visited, in handle order as a walk over every object would.
pub(super) fn cancelled(st: &mut State, op: OpId) -> Option<SimHandle> {
    let handles = noted(st, op);
    st.net.waiting.remove(&op);
    if !st.net.waiting_more.is_empty() {
        st.net.waiting_more.retain(|w| w.0 != op);
    }
    let mut listener = None;
    for h in handles {
        let Some(Object::Socket(Socket { state, .. })) = st.objects.find_mut(&h) else {
            continue;
        };
        let accepting = matches!(state, SocketState::Listening { .. });
        for waiters in state.waiters_mut() {
            if waiters.remove(op) && accepting {
                listener = Some(h);
            }
        }
    }
    listener
}

/// The sockets [`note`] recorded for `op`, in handle order.
pub(super) fn noted(st: &State, op: OpId) -> Vec<SimHandle> {
    let mut handles: Vec<SimHandle> = st.net.waiting.get(&op).copied().into_iter().collect();
    if !st.net.waiting_more.is_empty() {
        handles.extend(
            st.net
                .waiting_more
                .iter()
                .filter(|w| w.0 == op)
                .map(|w| w.1),
        );
        handles.sort_unstable();
    }
    handles
}

#[cfg(test)]
mod tests;
