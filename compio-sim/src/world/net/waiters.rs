//! The ops waiting on one direction of a socket: accepts on a listener,
//! reads or writes on a stream, receives on a datagram socket.
//!
//! Any number of ops may wait at once, as several tasks may share one
//! socket. When the socket becomes ready every waiter is woken, in the order
//! they started waiting, and each polls again: those that find nothing left
//! wait on. An op leaves the list only when it completes or is cancelled, so
//! the cancel of an op that was woken but not yet polled again still finds
//! the socket it waited on.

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

/// `op` on socket `h` completed: it waits no more.
pub(super) fn done(st: &mut State, h: SimHandle, op: OpId) {
    if let Some(Object::Socket(socket)) = st.objects.find_mut(&h) {
        for waiters in socket.state.waiters_mut() {
            waiters.remove(op);
        }
    }
}

/// `op` was cancelled: it leaves every socket it waited on. Returns the
/// listener it waited to accept on, if any.
pub(super) fn cancelled(st: &mut State, op: OpId) -> Option<SimHandle> {
    let mut listener = None;
    for (h, object) in st.objects.iter_mut() {
        let Object::Socket(Socket { state, .. }) = object else {
            continue;
        };
        let accepting = matches!(state, SocketState::Listening { .. });
        for waiters in state.waiters_mut() {
            if waiters.remove(op) && accepting {
                listener = Some(*h);
            }
        }
    }
    listener
}
