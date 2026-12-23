//! Listening, accepting and connecting, and cancelling a waiting accept or
//! connect.

use std::collections::VecDeque;
use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::task::{Poll, Waker};

use compio::driver::sim::{OpCx, OpId, SimHandle};
use socket2::SockAddr;

use super::bind::{autobind, bind_to_route, dissolve, forget_route};
use super::multicast::is_broadcast;
use super::packet::transmit;
use super::unix::{leave_peer, listener_for, unix_dgram_peer, unix_peer, unix_target};
use super::waiters::{self, Waiters};
use super::{Addr, Kind, Packet, Socket, SocketState};
use crate::Stream as RandomStream;
use crate::world::{Event, Object, State, errno};

pub(crate) fn listen(st: &mut State, h: SimHandle) -> io::Result<()> {
    let socket = st.socket(h)?;
    if socket.kind != Kind::Stream {
        return Err(errno(libc::EOPNOTSUPP));
    }
    match socket.state {
        SocketState::Listening { .. } => return Ok(()),
        // Only a socket that is neither connected nor connecting may listen.
        SocketState::Connecting { .. } | SocketState::Stream(_) => {
            return Err(errno(libc::EINVAL));
        }
        SocketState::Idle | SocketState::Dgram(_) => {}
    }
    // A Unix socket listens only under a name it was bound to.
    if socket.is_unix() && !matches!(socket.local, Some(Addr::Unix(Some(_)) | Addr::Abstract(_))) {
        return Err(errno(libc::EINVAL));
    }
    autobind(st, h, None)?;
    let socket = st.socket_mut(h)?;
    let local = socket.local.clone().expect("bound");
    let host = socket.host;
    // As on Linux, a Unix socket shut down for reading before it listened
    // refuses every connection, as one shut down while listening does.
    let refuses = socket.is_unix() && socket.idle_shut.0;
    socket.state = SocketState::Listening {
        queue: VecDeque::new(),
        accepts: Waiters::default(),
    };
    if !st.net.is_member(h) && !refuses {
        st.net.listeners.insert((host, local), h);
    }
    Ok(())
}

pub(crate) fn accept(
    st: &mut State,
    cx: &mut OpCx<'_>,
    h: SimHandle,
) -> Poll<io::Result<(SimHandle, SockAddr)>> {
    // Every result ends the wait, an error after a wait too.
    let poll = poll_accept(st, cx, h);
    if poll.is_ready() {
        waiters::done(st, h, cx.id());
    } else {
        waiters::note(st, h, cx.id());
    }
    poll
}

fn poll_accept(
    st: &mut State,
    cx: &mut OpCx<'_>,
    h: SimHandle,
) -> Poll<io::Result<(SimHandle, SockAddr)>> {
    let socket = st.socket_mut(h)?;
    // A Unix listener shut down for reading, before or while it listened,
    // refuses connections. Not being listed under its name isn't enough:
    // another socket may have taken a name that was unlinked.
    let refusing = socket.is_unix() && socket.idle_shut.0;
    let SocketState::Listening { queue, accepts } = &mut socket.state else {
        // As on Linux: a datagram socket can't accept at all, a stream
        // socket only while it listens.
        let code = if socket.kind == Kind::Dgram {
            libc::EOPNOTSUPP
        } else {
            libc::EINVAL
        };
        return Poll::Ready(Err(errno(code)));
    };
    match queue.pop_front() {
        Some((conn, from)) => {
            accepts.remove(cx.id());
            let name = st.socket(h)?.name(&from);
            Poll::Ready(Ok((conn, name)))
        }
        // As on Linux, a Unix listener shut down for reading fails an
        // accept with nothing queued.
        None if refusing => {
            accepts.remove(cx.id());
            Poll::Ready(Err(errno(libc::EINVAL)))
        }
        None => {
            accepts.wait(cx);
            Poll::Pending
        }
    }
}

/// An accept on `h` that may not wait (`O_NONBLOCK`). As Linux's
/// `unix_accept`, a Unix listener with nothing queued has nothing to give
/// (`EAGAIN`), even when shut down for reading, where an accept that waits
/// fails with `EINVAL`.
pub(crate) fn accept_nonblocking(
    st: &mut State,
    cx: &mut OpCx<'_>,
    h: SimHandle,
) -> Poll<io::Result<(SimHandle, SockAddr)>> {
    if let Ok(socket) = st.socket(h)
        && socket.is_unix()
        && matches!(&socket.state, SocketState::Listening { queue, .. } if queue.is_empty())
    {
        return Poll::Pending;
    }
    accept(st, cx, h)
}

pub(crate) fn connect(
    st: &mut State,
    cx: &mut OpCx<'_>,
    h: SimHandle,
    addr: &SockAddr,
) -> Poll<io::Result<()>> {
    // A pending connect is found by its op on cancel, as a waiting op is.
    let poll = poll_connect(st, cx, h, addr);
    if poll.is_ready() {
        waiters::done(st, h, cx.id());
    } else {
        waiters::note(st, h, cx.id());
    }
    poll
}

fn poll_connect(
    st: &mut State,
    cx: &mut OpCx<'_>,
    h: SimHandle,
    addr: &SockAddr,
) -> Poll<io::Result<()>> {
    let socket = st.socket_mut(h)?;
    // `AF_UNSPEC` dissolves a datagram socket's association.
    if addr.family() == libc::AF_UNSPEC as libc::sa_family_t
        && matches!(socket.state, SocketState::Dgram(_))
    {
        let connected = socket.peer.take().is_some();
        let old = match &mut socket.state {
            SocketState::Dgram(d) => d.unix_peer.take().filter(|_| connected),
            _ => None,
        };
        dissolve(st, h);
        if let Some(old) = old {
            leave_peer(st, h, old);
        }
        return Poll::Ready(Ok(()));
    }
    // Linux binds a datagram socket's port before it looks at the address,
    // so a connect that fails leaves it bound.
    if matches!(socket.state, SocketState::Dgram(_)) {
        autobind(st, h, None)?;
    }
    let socket = st.socket_mut(h)?;
    // A stream that listens, connects or is connected answers from its state
    // before Linux looks at the address; the state arms below don't use it.
    let busy = socket.kind == Kind::Stream && !matches!(socket.state, SocketState::Idle);
    if !busy {
        // To a `sockaddr_in`, an IPv6 stream finds it too short (`EINVAL`),
        // and an IPv6 datagram socket without an IPv4 side refuses the family.
        if socket.family == libc::AF_INET6 && addr.is_ipv4() {
            if socket.kind == Kind::Stream {
                return Poll::Ready(Err(errno(libc::EINVAL)));
            }
            if socket.check_family(addr).is_err() {
                return Poll::Ready(Err(errno(libc::EAFNOSUPPORT)));
            }
        }
        // An IPv6 socket on an IPv4 address of its own has no IPv6 side.
        let mapped = addr
            .as_socket_ipv6()
            .is_some_and(|a| a.ip().to_ipv4_mapped().is_some());
        if socket.family == libc::AF_INET6
            && addr.is_ipv6()
            && !mapped
            && !addr
                .as_socket_ipv6()
                .is_some_and(|a| a.ip().is_unspecified())
            && matches!(&socket.local, Some(Addr::Inet(SocketAddr::V4(a))) if !a.ip().is_unspecified())
        {
            return Poll::Ready(Err(errno(libc::EAFNOSUPPORT)));
        }
        socket.check_family(addr)?;
    }
    let v4_local = matches!(&socket.local, Some(Addr::Inet(SocketAddr::V4(_))));
    let named = if busy {
        Addr::from_sock(addr).unwrap_or(Addr::Unix(None))
    } else {
        Addr::from_sock(addr)?
    };
    let mut dest = this_host(named, v4_local);
    let broadcast_denied = matches!(&dest, Addr::Inet(d) if is_broadcast(d.ip()))
        && st
            .socket(h)?
            .int_option((libc::SOL_SOCKET, libc::SO_BROADCAST))
            == 0;
    let socket = st.socket_mut(h)?;
    let unix = socket.is_unix();
    // A Unix stream that listens or is connected looks its peer up first,
    // as Linux's unix_stream_connect does: a name no listener holds is
    // refused before the socket's own state answers.
    if unix && busy && matches!(dest, Addr::Unix(Some(_)) | Addr::Abstract(_)) {
        let host = socket.host;
        let peer = unix_peer(st, host, Kind::Stream, &mut dest)?;
        // A listener that refuses connections (shut down for reading)
        // isn't listed.
        let target = matches!(dest, Addr::Unix(Some(_))).then_some(peer);
        if listener_for(st, host, &dest, target).is_none() {
            return Poll::Ready(Err(errno(libc::ECONNREFUSED)));
        }
    }
    let socket = st.socket_mut(h)?;
    match &mut socket.state {
        SocketState::Dgram(_) => {
            // A datagram connect only sets the default peer, which a Unix
            // socket must find at once. As on Linux, a broadcast peer needs
            // `SO_BROADCAST`.
            if broadcast_denied {
                return Poll::Ready(Err(errno(libc::EACCES)));
            }
            let old = match &socket.state {
                SocketState::Dgram(d) if socket.peer.is_some() => d.unix_peer,
                _ => None,
            };
            let unix_peer = if dest.is_unix() {
                Some(unix_dgram_peer(st, h, &mut dest, None)?)
            } else {
                None
            };
            autobind(st, h, Some(&dest))?;
            bind_to_route(st, h, &dest)?;
            let socket = st.socket_mut(h)?;
            socket.peer = Some(dest);
            if let SocketState::Dgram(d) = &mut socket.state {
                d.unix_peer = unix_peer;
            }
            // Connected to another socket now, it leaves the old one.
            if let Some(old) = old
                && unix_peer != Some(old)
            {
                leave_peer(st, h, old);
            }
            Poll::Ready(Ok(()))
        }
        SocketState::Connecting { op, waker, result } => match result.take() {
            // Only a failure is left here; success turns the socket into a stream.
            Some(err) => {
                socket.state = SocketState::Idle;
                // As Linux's tcp_disconnect, a failed TCP connect forgets a shutdown.
                if !socket.is_unix() {
                    socket.idle_shut = (false, false);
                }
                Poll::Ready(Err(err))
            }
            None => {
                *op = cx.id();
                *waker = cx.waker().clone();
                Poll::Pending
            }
        },
        SocketState::Stream(stream) if stream.connect_pending => {
            stream.connect_pending = false;
            Poll::Ready(Ok(()))
        }
        SocketState::Stream(_) => Poll::Ready(Err(errno(libc::EISCONN))),
        // A TCP listener counts as connected, as on Linux; a Unix one finds
        // the connect invalid.
        SocketState::Listening { .. } => {
            Poll::Ready(Err(errno(if unix { libc::EINVAL } else { libc::EISCONN })))
        }
        SocketState::Idle => {
            let mut target = None;
            if socket.is_unix() {
                let host = socket.host;
                match &dest {
                    // A path finds its socket now, as the kernel resolves it
                    // at once: see `unix_target`.
                    Addr::Unix(Some(_)) => (dest, target) = unix_target(st, host, &dest)?,
                    // An abstract name nobody listens on is refused on arrival.
                    Addr::Abstract(_) => {}
                    _ => return Poll::Ready(Err(errno(libc::EINVAL))),
                }
            }
            autobind(st, h, Some(&dest))?;
            // A socket bound to the unspecified address connects from the
            // route's source address, keeping its port.
            bind_to_route(st, h, &dest)?;
            let socket = st.socket_mut(h)?;
            socket.peer = Some(dest.clone());
            // An unnamed Unix socket connects from no name.
            let from = socket.local.clone().unwrap_or(Addr::Unix(None));
            let host = socket.host;
            let to_host = st.net.route(host, &dest);
            let socket = st.socket_mut(h)?;
            socket.state = SocketState::Connecting {
                op: cx.id(),
                waker: cx.waker().clone(),
                result: None,
            };
            socket.connect_attempt += 1;
            let attempt = socket.connect_attempt;
            transmit(
                st,
                h,
                Packet::Syn {
                    client: h,
                    attempt,
                    from,
                    to: dest,
                    to_host,
                    target,
                },
            );
            if let Some(timeout) = st.config.connect_timeout
                && !st.socket(h)?.is_unix()
            {
                let key = st.schedule(st.now + timeout, Event::ConnectTimeout(h));
                st.net.connect_timeouts.insert(h, key);
            }
            // A Unix connect completes at once.
            let socket = st.socket_mut(h)?;
            match &mut socket.state {
                SocketState::Stream(s) if s.connect_pending => {
                    s.connect_pending = false;
                    Poll::Ready(Ok(()))
                }
                SocketState::Connecting { result, .. } if result.is_some() => {
                    let err = result.take().expect("checked");
                    socket.state = SocketState::Idle;
                    // As Linux's tcp_disconnect, a failed TCP connect forgets a shutdown.
                    if !socket.is_unix() {
                        socket.idle_shut = (false, false);
                    }
                    Poll::Ready(Err(err))
                }
                _ => Poll::Pending,
            }
        }
    }
}

/// The connect timeout of socket `h` expired while its connect waited for
/// the handshake: the connect fails with `ETIMEDOUT`. A SYN-ACK that arrives
/// later is answered with a RST.
pub(crate) fn connect_timed_out(st: &mut State, h: SimHandle) {
    // A handshake that ended removed its timeout from the queue.
    st.net.connect_timeouts.remove(&h);
    if let Ok(Socket {
        state: SocketState::Connecting { waker, result, .. },
        ..
    }) = st.socket_mut(h)
        && result.is_none()
    {
        *result = Some(errno(libc::ETIMEDOUT));
        waker.wake_by_ref();
    } else {
        return;
    }
    forget_route(st, h);
}

pub(crate) fn cancel(st: &mut State, op: OpId) {
    // A cancelled connect aborts the attempt; the socket is unusable after.
    // Only a pending connect sets a socket connecting under its op, and the
    // index holds it; op 0, which a finished attempt leaves, needs the walk.
    let connecting = |h: &SimHandle, o: &Object| match o {
        Object::Socket(Socket {
            state: SocketState::Connecting { op: o, .. },
            ..
        }) => (*o == op).then_some(*h),
        _ => None,
    };
    let aborted = if op == OpId::new(0) {
        st.objects.iter().find_map(|(h, o)| connecting(h, o))
    } else {
        let noted = waiters::noted(st, op);
        noted
            .iter()
            .find_map(|h| st.objects.find(h).and_then(|o| connecting(h, o)))
    };
    if let Some(h) = aborted
        && let Ok(socket) = st.socket_mut(h)
    {
        socket.state = SocketState::Connecting {
            op,
            waker: Waker::noop().clone(),
            result: Some(errno(libc::ECONNABORTED)),
        };
        clear_connect_timeout(st, h);
    }
    if let Some(listener) = waiters::cancelled(st, op) {
        cancel_accept(st, listener);
    }
}

/// A cancelled accept may still take a connection, as on io_uring when one
/// arrives just as the op is cancelled: the driver then closes it, and the
/// client sees it close. With the probability of
/// [`Builder::cancelled_accept_lands`](crate::Builder::cancelled_accept_lands),
/// the head of the queue is taken and closed. Draws only when the queue
/// holds a connection and the fault is on.
fn cancel_accept(st: &mut State, h: SimHandle) {
    let queued = matches!(
        st.socket(h),
        Ok(Socket {
            state: SocketState::Listening { queue, .. },
            ..
        }) if !queue.is_empty()
    );
    let p = st
        .net
        .faults
        .cancelled_accept_lands
        .unwrap_or(st.config.cancelled_accept_lands);
    if !queued || !st.chance(RandomStream::Net, p) {
        return;
    }
    let taken = match st.socket_mut(h) {
        Ok(Socket {
            state: SocketState::Listening { queue, .. },
            ..
        }) => queue.pop_front(),
        _ => None,
    };
    if let Some((conn, _)) = taken {
        st.close_object(conn, true);
    }
}

/// A connect of `h` that was abandoned leaves the socket idle, as a failed
/// connect does, so that it can try again.
pub(crate) fn reset_aborted(st: &mut State, h: SimHandle) {
    if let Ok(socket) = st.socket_mut(h)
        && matches!(socket.state, SocketState::Connecting { .. })
    {
        socket.state = SocketState::Idle;
        // As Linux's tcp_disconnect, a failed TCP connect forgets a shutdown.
        if !socket.is_unix() {
            socket.idle_shut = (false, false);
        }
    }
}

/// The connect of `h` no longer waits for its handshake: drop its timeout.
pub(super) fn clear_connect_timeout(st: &mut State, h: SimHandle) {
    if let Some(key) = st.net.connect_timeouts.remove(&h) {
        st.events.remove(&key);
    }
}

/// A non-blocking `connect(2)` of socket `h` through libc, on a socket open
/// with `O_NONBLOCK`. As on Linux, a connect that must wait for its
/// handshake fails with `EINPROGRESS` and goes on: `SO_ERROR` reports how
/// it ended, and a connect after it gives `EALREADY` while it waits, then
/// success once, then `EISCONN`. A datagram or Unix connect completes at
/// once.
pub(crate) fn connect_nonblocking(st: &mut State, h: SimHandle, addr: &SockAddr) -> io::Result<()> {
    // No driver op waits on this attempt, so no cancel can name the id.
    const ID: u64 = u64::MAX - 2;
    if let SocketState::Connecting { result: None, .. } = st.socket(h)?.state {
        return Err(errno(libc::EALREADY));
    }
    st.hold(h);
    let mut cx = OpCx::new(OpId::new(ID), Waker::noop());
    match connect(st, &mut cx, h, addr) {
        Poll::Ready(result) => result,
        Poll::Pending => Err(errno(libc::EINPROGRESS)),
    }
}

/// As on Linux, the unspecified address `named` means this host, over
/// loopback; a socket on an IPv4 address of its own (`v4_local`) takes `::`
/// as IPv4 loopback.
pub(super) fn this_host(named: Addr, v4_local: bool) -> Addr {
    match named {
        Addr::Inet(a) if a.ip().is_unspecified() => {
            let ip = match a {
                SocketAddr::V4(_) => IpAddr::V4(Ipv4Addr::LOCALHOST),
                SocketAddr::V6(_) if v4_local => IpAddr::V4(Ipv4Addr::LOCALHOST),
                SocketAddr::V6(_) => IpAddr::V6(Ipv6Addr::LOCALHOST),
            };
            Addr::Inet(SocketAddr::new(ip, a.port()))
        }
        named => named,
    }
}
