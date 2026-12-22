//! A TCP SYN that meets a socket connecting back to it: Linux's
//! simultaneous open, and a socket that connects to its own address.

use compio::driver::sim::SimHandle;

use super::arrive::stream_mut;
use super::close::hold_in_time_wait;
use super::connect::clear_connect_timeout;
use super::options::{arm_keepalive, heard};
use super::{Addr, Kind, Socket, SocketState, Stream};
use crate::world::tcp_info::Counters;
use crate::world::{Host, State};

/// What a SYN that no listener takes finds at its destination.
pub(super) enum Crossing {
    /// A socket whose own connect is under way to the SYN's source: the two
    /// open the connection together (a socket that connects to its own
    /// address meets itself).
    Open(SimHandle),
    /// The other SYN of a simultaneous open that already paired the two.
    Crossed,
    /// A socket that meets itself, shut down for writing: the connect is
    /// aborted.
    Aborted,
    /// Nothing that takes it: the connect is refused.
    None,
}

/// A SYN from `client`, sent from `from`, reached `to` on `to_host`, where
/// nothing listens. As on Linux, a TCP socket there in SYN-SENT towards
/// `from` answers it as a simultaneous open: it is connected at once, and
/// the SYN-ACK connects the client. A socket that connects to its own
/// address does this with itself.
pub(super) fn crossing(
    st: &mut State,
    client: SimHandle,
    attempt: u64,
    from: &Addr,
    to_host: Host,
    to: &Addr,
) -> Crossing {
    let Addr::Inet(_) = to else {
        return Crossing::None;
    };
    // The SYN of an attempt that was given up opens nothing.
    if st
        .socket(client)
        .is_ok_and(|c| c.connect_attempt != attempt)
    {
        return Crossing::None;
    }
    let Some(target) = st.net.lookup(Kind::Stream, to_host, to) else {
        return Crossing::None;
    };
    if matches!(
        st.socket(client),
        Ok(Socket {
            state: SocketState::Stream(Stream { peer: Some(p), .. }),
            ..
        }) if *p == target
    ) {
        return Crossing::Crossed;
    }
    let Ok(socket) = st.socket_mut(target) else {
        return Crossing::None;
    };
    if !matches!(socket.state, SocketState::Connecting { result: None, .. })
        || socket.peer.as_ref() != Some(from)
    {
        return Crossing::None;
    }
    let (read_shut, write_shut) = socket.idle_shut;
    // As on Linux, a socket shut down for writing before it connected
    // can't open with itself: the connection ends at once in TIME_WAIT,
    // which holds the address.
    if target == client && write_shut {
        hold_in_time_wait(st, client);
        return Crossing::Aborted;
    }
    if target != client {
        let SocketState::Connecting { waker, .. } = std::mem::replace(
            &mut socket.state,
            SocketState::Stream(Stream {
                peer: Some(client),
                connect_pending: true,
                read_shut,
                write_shut,
                ..Default::default()
            }),
        ) else {
            unreachable!()
        };
        waker.wake();
        clear_connect_timeout(st, target);
        heard(st, target);
        let now = st.now;
        if let Some(s) = stream_mut(st, target) {
            s.counters = Counters::new(now);
        }
        arm_keepalive(st, target);
    }
    Crossing::Open(target)
}
