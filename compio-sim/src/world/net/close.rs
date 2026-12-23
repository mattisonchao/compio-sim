//! Shutting down and closing sockets, and the TIME_WAIT that follows.

use std::io;
use std::net::Shutdown;
use std::time::Duration;

use compio::driver::sim::SimHandle;

use super::arrive::{stream_mut, wake_writer};
use super::bind::{forget_route, release_port};
use super::connect::clear_connect_timeout;
use super::options::clear_keepalive;
use super::packet::{PEER_HOST, peer_host, transmit, transmit_from};
use super::{Addr, FIN_WAIT_TIMEOUT, Kind, Packet, Socket, SocketState, TimeWait};
use crate::world::{Host, Object, State, errno};

pub(crate) fn shutdown(st: &mut State, h: SimHandle, how: Shutdown) -> io::Result<()> {
    let socket = st.socket_mut(h)?;
    let unix = socket.is_unix();
    let stream = match &mut socket.state {
        // A reset connection is closed, and so is one closed both ways:
        // Linux finds nothing to shut down.
        SocketState::Stream(stream) if (stream.reset || stream.closed_both_ways()) && !unix => {
            return Err(errno(libc::ENOTCONN));
        }
        SocketState::Stream(stream) => stream,
        // A TCP connect still waiting for its handshake is aborted, as
        // Linux's tcp_disconnect does in any direction: it fails with
        // `ECONNRESET`, and the socket can connect again.
        SocketState::Connecting {
            result: result @ None,
            waker,
            ..
        } if !unix => {
            *result = Some(errno(libc::ECONNRESET));
            waker.wake_by_ref();
            socket.idle_shut = (false, false);
            clear_connect_timeout(st, h);
            forget_route(st, h);
            return Ok(());
        }
        // Shutting down a listener's read side stops new connections (see
        // `stop_listening`); its write side has nothing to shut.
        SocketState::Listening { .. } => {
            if matches!(how, Shutdown::Read | Shutdown::Both) {
                // As Linux's tcp_disconnect, which also forgets a shutdown
                // recorded before a TCP socket listened.
                if !unix {
                    socket.idle_shut = (false, false);
                }
                stop_listening(st, h);
            }
            return Ok(());
        }
        // Linux records an IP datagram socket's shutdown even when it has no
        // peer and the call fails with `ENOTCONN`.
        SocketState::Dgram(dgram) if !unix => {
            if matches!(how, Shutdown::Write | Shutdown::Both) {
                dgram.write_shut = true;
            }
            if matches!(how, Shutdown::Read | Shutdown::Both) {
                dgram.read_shut = true;
                dgram.readers.wake_all();
            }
            return match socket.peer {
                Some(_) => Ok(()),
                None => Err(errno(libc::ENOTCONN)),
            };
        }
        // A Unix datagram socket, connected or not, keeps its shutdown, as
        // on Linux: a send after `SHUT_WR` fails with `EPIPE`, and so does a
        // send to it after `SHUT_RD`.
        SocketState::Dgram(dgram) => {
            if matches!(how, Shutdown::Write | Shutdown::Both) {
                dgram.write_shut = true;
            }
            if matches!(how, Shutdown::Read | Shutdown::Both) {
                dgram.read_shut = true;
                dgram.readers.wake_all();
            }
            return Ok(());
        }
        // Linux records a stream socket's shutdown before it connects, and a
        // connection it makes later starts shut that way. It shuts a Unix
        // socket down in any state; for TCP the call fails.
        SocketState::Idle => {
            let (read, write) = &mut socket.idle_shut;
            *read |= matches!(how, Shutdown::Read | Shutdown::Both);
            *write |= matches!(how, Shutdown::Write | Shutdown::Both);
            return if unix {
                Ok(())
            } else {
                Err(errno(libc::ENOTCONN))
            };
        }
        _ if unix => return Ok(()),
        _ => return Err(errno(libc::ENOTCONN)),
    };
    let read = matches!(how, Shutdown::Read | Shutdown::Both);
    if read {
        stream.read_shut = true;
        stream.readers.wake_all();
    }
    // A Unix peer's writes waiting for room fail now, as on Linux.
    if read
        && unix
        && let Some(peer) = stream.peer
        && let Some(other) = stream_mut(st, peer)
    {
        wake_writer(other);
    }
    let Some(stream) = stream_mut(st, h) else {
        return Ok(());
    };
    if matches!(how, Shutdown::Write | Shutdown::Both) && !stream.write_shut {
        stream.write_shut = true;
        // A write waiting for room fails now with `EPIPE`, as on Linux.
        wake_writer(stream);
        stream.fin_first = !stream.eof;
        if let Some(peer) = stream.peer {
            let to_host = peer_host(st, h);
            let from_host = st.socket(h).map_or(st.host, |s| s.host);
            transmit(
                st,
                h,
                Packet::Fin {
                    to: peer,
                    from_host,
                    to_host,
                    closed: false,
                },
            );
        }
    }
    connection_over(st, h);
    Ok(())
}

/// The TCP connection of `h`, a socket still open, may have closed both
/// ways. As on Linux, the socket is then closed: a port the system picked
/// goes back, and when it closed first its address stays held in
/// TIME_WAIT, which starts now.
pub(super) fn connection_over(st: &mut State, h: SimHandle) {
    let Ok(socket) = st.socket(h) else {
        return;
    };
    let SocketState::Stream(stream) = &socket.state else {
        return;
    };
    if socket.is_unix() || !stream.closed_both_ways() {
        return;
    }
    if stream.fin_first {
        hold_in_time_wait(st, h);
    }
    release_port(st, h);
}

/// The connection of `h`, a socket still open, ended in TIME_WAIT: its
/// address stays held for the configured time, from now.
pub(super) fn hold_in_time_wait(st: &mut State, h: SimHandle) {
    let Ok(socket) = st.socket(h) else {
        return;
    };
    if let Some(duration) = st.config.time_wait
        && let Some(Addr::Inet(addr)) = socket.local
        && !st.net.time_wait.iter().any(|t| t.conn == h)
    {
        let entry = TimeWait {
            host: socket.host,
            addr,
            dual: st.net.dual_stack.contains(&h),
            reuse_addr: socket.reuse_addr(),
            reuse_port: socket.reuse_port(),
            peer: socket.peer.clone(),
            connect_bound: st.net.connect_bound.contains_key(&h),
            conn: h,
            fin_received: true,
            until: st.now + duration,
        };
        st.net.expire_time_wait(st.now);
        st.net.time_wait.push(entry);
    }
}

/// Listener `h` is shut down for reading. A TCP listener stops listening:
/// the connections nobody accepted are reset, waiting accepts fail with
/// `EINVAL`, and, as on Linux, a port the system picked is free for another
/// socket (listening again binds a new one), while a port the program chose
/// stays bound. A Unix listener, as on Linux, keeps its name and the
/// connections already queued, which can still be accepted, but refuses
/// new ones, even after another `listen`.
fn stop_listening(st: &mut State, h: SimHandle) {
    let Ok(socket) = st.socket_mut(h) else {
        return;
    };
    let host = socket.host;
    if socket.is_unix() {
        let local = socket.local.clone();
        // It refuses connections from now on, and accepts waiting on an
        // empty queue fail now (see `accept`).
        socket.idle_shut.0 = true;
        if let SocketState::Listening { accepts, .. } = &mut socket.state {
            accepts.wake_all();
        }
        if let Some(local) = local
            && st.net.listeners.get(&(host, local.clone())) == Some(&h)
        {
            st.net.listeners.remove(&(host, local));
        }
        return;
    }
    let SocketState::Listening { queue, accepts } =
        std::mem::replace(&mut socket.state, SocketState::Idle)
    else {
        return;
    };
    accepts.wake_all();
    let local = socket.local.clone();
    if let Some(local) = local
        && st.net.listeners.get(&(host, local.clone())) == Some(&h)
    {
        st.net.listeners.remove(&(host, local));
    }
    release_port(st, h);
    for (conn, _) in queue {
        if let Some(Object::Socket(s)) = st.remove_object(conn) {
            let _ = close_stream(st, host, false, s.state, true);
        }
    }
}

/// Drop a socket without telling anyone, as on a power loss: its address is
/// free again and its peers keep a half-open connection until they time out.
/// Connections waiting to be accepted vanish too.
pub(crate) fn forget(st: &mut State, h: SimHandle, socket: Socket) {
    clear_connect_timeout(st, h);
    clear_keepalive(st, h);
    if let Some(local) = &socket.local {
        st.net.unbind(socket.kind, socket.host, local, h);
    }
    st.net.programs.remove(&h);
    if let SocketState::Listening { queue, .. } = socket.state {
        for (conn, _) in queue {
            st.remove_object(conn);
        }
    }
}

pub(crate) fn close(st: &mut State, h: SimHandle, socket: Socket) {
    clear_connect_timeout(st, h);
    clear_keepalive(st, h);
    let unix = socket.is_unix();
    // `SO_LINGER` with a zero timeout aborts: a RST, and no TIME_WAIT.
    let abort = socket.lingers_zero();
    let mut socket = socket;
    release_local(st, h, &mut socket);
    st.net.programs.remove(&h);
    match socket.state {
        SocketState::Listening { queue, .. } => {
            // Connections nobody accepted are reset.
            for (conn, _) in queue {
                if let Some(Object::Socket(s)) = st.remove_object(conn) {
                    let _ = close_stream(st, socket.host, unix, s.state, true);
                }
            }
        }
        state @ SocketState::Stream(_) => {
            let at = close_stream(st, socket.host, unix, state, abort);
            let now = st.now;
            st.net.note_closed(now, h, socket.host, at);
        }
        _ => {}
    }
}

/// Socket `h` is closing: its address goes, or stays held in TIME_WAIT,
/// as Linux decides at `close(2)`. Done once: the socket keeps no local
/// address after.
fn release_local(st: &mut State, h: SimHandle, socket: &mut Socket) {
    if socket.local.is_none() {
        return;
    }
    // `SO_LINGER` with a zero timeout aborts: no TIME_WAIT.
    if !socket.lingers_zero() {
        enter_time_wait(st, h, socket);
    }
    if let Some(local) = socket.local.take() {
        st.net.unbind(socket.kind, socket.host, &local, h);
    }
}

/// The program closed the last fd of socket `h`: release its address now,
/// before `close(2)` returns, as Linux does. The world's close, which the
/// driver reports when it next runs, does the rest: FIN or RST, and the
/// connections waiting to be accepted.
pub(crate) fn release_on_close(st: &mut State, h: SimHandle) {
    if !matches!(st.objects.get(&h), Some(Object::Socket(_))) {
        return;
    }
    let Some(Object::Socket(mut socket)) = st.objects.remove(&h) else {
        return;
    };
    release_local(st, h, &mut socket);
    st.objects.insert(h, Object::Socket(socket));
}

/// Socket `h` is closing: when it closes a TCP connection first, with a FIN
/// rather than a RST, its address stays held: in FIN_WAIT until the peer's
/// FIN arrives ([`peer_fin_after_close`]), then in TIME_WAIT for the
/// configured time. A FIN that arrived before the close starts TIME_WAIT
/// now.
fn enter_time_wait(st: &mut State, h: SimHandle, socket: &Socket) {
    let Some(duration) = st.config.time_wait else {
        return;
    };
    let (Some(Addr::Inet(addr)), SocketState::Stream(stream)) = (&socket.local, &socket.state)
    else {
        return;
    };
    let first = if stream.write_shut {
        stream.fin_first
    } else {
        !stream.eof
    };
    // Unread data turns the close into a RST.
    let fin = stream.inbox.is_empty() && !stream.reset && !stream.timed_out;
    // A connection that closed both ways while open was settled then
    // ([`connection_over`]): as on Linux, closing its socket starts nothing.
    if socket.kind != Kind::Stream
        || stream.peer.is_none()
        || !first
        || !fin
        || stream.closed_both_ways()
    {
        return;
    }
    st.net.expire_time_wait(st.now);
    st.net.time_wait.push(TimeWait {
        host: socket.host,
        addr: *addr,
        dual: st.net.dual_stack.contains(&h),
        reuse_addr: socket.reuse_addr(),
        reuse_port: socket.reuse_port(),
        peer: socket.peer.clone(),
        connect_bound: st.net.connect_bound.contains_key(&h),
        conn: h,
        fin_received: stream.eof,
        until: st.now
            + if stream.eof {
                duration
            } else {
                FIN_WAIT_TIMEOUT
            },
    });
}

/// The peer's FIN reached `conn`, a socket that closed first: its
/// connection leaves FIN_WAIT for TIME_WAIT, which starts now.
pub(super) fn peer_fin_after_close(st: &mut State, conn: SimHandle) {
    let (now, duration) = (st.now, st.config.time_wait);
    if let Some(t) = st
        .net
        .time_wait
        .iter_mut()
        .find(|t| t.conn == conn && !t.fin_received && t.until > now)
        && let Some(duration) = duration
    {
        t.fin_received = true;
        t.until = now + duration;
    }
}

/// What reached a socket after it closed first.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Late {
    Reset,
    Data,
}

/// A RST or data reached `conn`, a socket that closed first. As in Linux,
/// a RST ends its connection in FIN_WAIT or TIME_WAIT (`tcp_rfc1337` is off
/// by default), and data ends it in FIN_WAIT, where nothing more can be
/// read: its address is free.
pub(super) fn abort_after_close(st: &mut State, conn: SimHandle, late: Late) {
    st.net
        .time_wait
        .retain(|t| t.conn != conn || (t.fin_received && late == Late::Data));
}

/// Returns when the last packet it sends arrives, zero if it sends none.
fn close_stream(
    st: &mut State,
    src: Host,
    unix: bool,
    state: SocketState,
    force_reset: bool,
) -> Duration {
    let SocketState::Stream(stream) = state else {
        return Duration::ZERO;
    };
    let Some(peer) = stream.peer else {
        return Duration::ZERO;
    };
    // A TCP connection closed both ways is over: as on Linux, closing its
    // socket sends nothing, unread data and `SO_LINGER` aside.
    if stream.closed_both_ways() && !unix {
        return Duration::ZERO;
    }
    // A reset connection, or one keep-alive gave up on, is closed already:
    // Linux sends nothing more, not even a FIN.
    if stream.reset && !unix {
        return Duration::ZERO;
    }
    let to_host = stream.peer_host.expect(PEER_HOST);
    // Closing with unread data resets the connection, as Linux does.
    let packet = if force_reset || !stream.inbox.is_empty() {
        Packet::Rst {
            to: peer,
            from_host: src,
            to_host,
        }
    } else {
        Packet::Fin {
            to: peer,
            from_host: src,
            to_host,
            closed: true,
        }
    };
    transmit_from(st, src, unix, stream.last_arrival, packet)
}
