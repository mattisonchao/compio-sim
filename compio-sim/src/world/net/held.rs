//! Whether an open connection holds the address a TCP bind asks for, and
//! the list of streams by port that answers it in a large simulation.

use std::io;
use std::net::SocketAddr;

use compio::driver::sim::SimHandle;

use super::port_index::PortIndex;
use super::table::overlaps;
use super::{Addr, Kind, SocketState};
use crate::world::{Host, Object, State};

/// Whether a connection holds the TCP address `addr` of `host` against
/// socket `h`: an open connection (accepted, or connected), or one in
/// TIME_WAIT. As in Linux, `SO_REUSEADDR` on both sockets lets `h` bind over
/// it, and so does `SO_REUSEPORT` on both. Listeners and other bound
/// sockets are [`Net::in_use`]'s.
pub(super) fn held(
    st: &State,
    h: SimHandle,
    host: Host,
    addr: SocketAddr,
    dual: bool,
) -> io::Result<bool> {
    let socket = st.socket(h)?;
    let (reuse_addr, reuse_port) = (socket.reuse_addr(), socket.reuse_port());
    let shares = |holder_addr: bool, holder_port: bool| {
        (reuse_addr && holder_addr) || (reuse_port && holder_port)
    };
    let holds = |other: SimHandle| {
        let Some(Object::Socket(s)) = st.objects.find(&other) else {
            return false;
        };
        let (Some(Addr::Inet(local)), SocketState::Stream(stream)) = (&s.local, &s.state) else {
            return false;
        };
        // A reset or timed-out connection has let its port go.
        other != h
            && s.host == host
            && s.kind == Kind::Stream
            && !stream.reset
            && !stream.timed_out
            && overlaps(addr, dual, *local, st.net.dual_stack.contains(&other))
            && !shares(s.reuse_addr(), s.reuse_port())
    };
    // Only a stream on the same port can hold the address.
    let open = match &st.net.stream_ports {
        Some(index) => index.any(host, addr.port(), holds),
        None => st.objects.iter().any(|(other, _)| holds(*other)),
    };
    Ok(open
        || st.net.time_wait_any(host, addr.port(), |t| {
            t.host == host
                && t.until > st.now
                && overlaps(addr, dual, t.addr, t.dual)
                && !shares(t.reuse_addr, t.reuse_port)
        }))
}

/// From this many objects, a bind finds the streams on its port through
/// `Net::stream_ports` instead of walking every object. Keeping the index
/// costs every connect and accept a little, so small simulations do without.
const LIST_STREAMS_FROM: usize = 256;

/// Lists every stream with an address under its port, once a bind finds
/// [`LIST_STREAMS_FROM`] objects. The list is kept from then on.
pub(super) fn list_streams(st: &mut State) {
    if st.net.stream_ports.is_some() || st.objects.len() < LIST_STREAMS_FROM {
        return;
    }
    let mut index = PortIndex::default();
    for (h, object) in st.objects.iter_mut() {
        if let Object::Socket(s) = object
            && s.kind == Kind::Stream
            && let Some(Addr::Inet(local)) = &s.local
        {
            s.port_listed = Some(local.port());
            index.insert(s.host, local.port(), *h);
        }
    }
    st.net.stream_ports = Some(index);
}

/// Stream `h` took `port`: list it there for the bind check ([`held`]), if
/// streams are listed.
pub(super) fn list_stream(st: &mut State, h: SimHandle, port: u16) {
    if st.net.stream_ports.is_none() {
        return;
    }
    let Ok(socket) = st.socket_mut(h) else {
        return;
    };
    let host = socket.host;
    let old = socket.port_listed.replace(port);
    if old == Some(port) {
        return;
    }
    let index = st.net.stream_ports.as_mut().expect("checked");
    if let Some(old) = old {
        index.remove(host, old, h);
    }
    index.insert(host, port, h);
}
