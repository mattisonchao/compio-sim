//! Delivering a packet that arrives at its destination.

use std::net::{IpAddr, SocketAddr};
use std::task::Waker;
use std::time::Duration;

use compio::driver::sim::{OpId, SimHandle};
use socket2::SockAddr;

use super::bind::{forget_route, release_port};
use super::close::{
    Late, abort_after_close, connection_over, hold_in_time_wait, peer_fin_after_close,
};
use super::connect::clear_connect_timeout;
use super::options::{arm_keepalive, clear_keepalive, heard};
use super::packet::{flow_hash, is_unix, transmit_from};
use super::unix::listener_for;
use super::{Addr, Kind, Packet, Received, Socket, SocketState, Stream};
use crate::Stream as RandomStream;
use crate::world::tcp_info::Counters;
use crate::world::{Host, Object, State, errno};

/// The receiver of `sender`'s bytes read (or dropped) `n` of them: they
/// leave the sender's buffers, and a write waiting for room may go on.
pub(super) fn read_by_peer(st: &mut State, sender: Option<SimHandle>, n: usize) {
    if let Some(s) = sender.and_then(|h| stream_mut(st, h)) {
        s.unread = s.unread.saturating_sub(n);
        wake_writer(s);
    }
}

pub(super) fn wake_writer(s: &mut Stream) {
    s.writers.wake_all();
}

/// Stream `h` is reset, by an RST that arrived or by the network: both
/// directions fail, and, as on Linux, a port the system picked and an
/// address a route chose are given back. Whether `h` is a stream.
pub(super) fn break_connection(st: &mut State, h: SimHandle) -> bool {
    let Some(s) = stream_mut(st, h) else {
        clear_keepalive(st, h);
        return false;
    };
    s.reset = true;
    s.peer_closed = true;
    s.readers.wake_all();
    wake_writer(s);
    release_port(st, h);
    clear_keepalive(st, h);
    true
}

pub(super) fn stream_mut(st: &mut State, h: SimHandle) -> Option<&mut Stream> {
    match st.objects.get_mut(&h) {
        Some(Object::Socket(Socket {
            state: SocketState::Stream(s),
            ..
        })) => Some(s),
        _ => None,
    }
}

/// A packet reaches its destination.
pub(crate) fn arrive(st: &mut State, packet: Packet) {
    match packet {
        Packet::Syn {
            client,
            attempt,
            from,
            to,
            to_host,
            target,
            from_host,
        } => {
            let listener = listener_for(st, to_host, &to, target);
            // A `SO_REUSEPORT` group spreads connections over its listening
            // sockets: by its program, run on the SYN's (empty) payload, or
            // at random.
            let listener = listener.and_then(|l| {
                let ready: Vec<_> = st
                    .net
                    .group(l)
                    .into_iter()
                    .filter(|c| {
                        matches!(
                            st.socket(*c),
                            Ok(Socket {
                                state: SocketState::Listening { .. },
                                ..
                            })
                        )
                    })
                    .collect();
                if let Some(steered) = st.net.steer(l, &ready, &[]) {
                    return Some(steered);
                }
                match ready.len() {
                    0 => None,
                    1 => Some(ready[0]),
                    n => Some(ready[st.shared.below(RandomStream::Net, n as u64) as usize]),
                }
            });
            let result = match listener {
                Some(l) => {
                    let local = match (&to, st.socket(l).ok().and_then(|s| s.local.clone())) {
                        (Addr::Inet(dialed), _) => Addr::Inet(*dialed),
                        (Addr::Unix(_) | Addr::Abstract(_), local) => {
                            local.unwrap_or(Addr::Unix(None))
                        }
                    };
                    let server = Socket {
                        host: to_host,
                        family: st.socket(l).map(|s| s.family).unwrap_or(libc::AF_INET),
                        kind: Kind::Stream,
                        protocol: st.socket(l).map(|s| s.protocol).unwrap_or(0),
                        local: Some(local),
                        stale_name: None,
                        routed: false,
                        addr_locked: false,
                        idle_shut: (false, false),
                        connect_attempt: 0,
                        peer: Some(from.clone()),
                        // An accepted socket takes the listener's options,
                        // buffer sizes included.
                        options: st.socket(l).map(|s| s.options.clone()).unwrap_or_default(),
                        state: SocketState::Stream(Stream {
                            peer: Some(client),
                            last_arrival: st.now,
                            last_heard: st.now,
                            counters: Counters::new(st.now),
                            ..Default::default()
                        }),
                    };
                    let conn = st.new_handle(Object::Socket(server));
                    st.inherit_owner(conn, l);
                    arm_keepalive(st, conn);
                    if let Ok(Socket {
                        state: SocketState::Listening { queue, accepts },
                        ..
                    }) = st.socket_mut(l)
                    {
                        queue.push_back((conn, from));
                        accepts.wake_all();
                    }
                    Ok(conn)
                }
                None => match crossing(st, client, attempt, &from, to_host, &to) {
                    Crossing::Open(peer) => Ok(peer),
                    Crossing::Crossed => return,
                    Crossing::Aborted => Err(errno(libc::ECONNABORTED)),
                    Crossing::None => Err(errno(libc::ECONNREFUSED)),
                },
            };
            let server = result.as_ref().ok().copied();
            let unix = to.is_unix();
            let at = transmit_from(
                st,
                to_host,
                unix,
                Duration::ZERO,
                Packet::SynAck {
                    client,
                    client_host: from_host,
                    attempt,
                    result,
                },
            );
            // What the server sends goes out after its SYN-ACK.
            if let Some(server) = server
                && let Some(s) = stream_mut(st, server)
            {
                s.last_arrival = at;
            }
        }
        Packet::SynAck {
            client,
            client_host,
            attempt,
            result,
        } => match st.socket_mut(client) {
            // Only the attempt that sent the SYN takes its SYN-ACK.
            Ok(
                socket @ Socket {
                    state: SocketState::Connecting { result: None, .. },
                    ..
                },
            ) if socket.connect_attempt == attempt => {
                let SocketState::Connecting { waker, .. } = std::mem::replace(
                    &mut socket.state,
                    SocketState::Connecting {
                        op: OpId::new(0),
                        waker: Waker::noop().clone(),
                        result: None,
                    },
                ) else {
                    unreachable!()
                };
                let failed = result.is_err();
                match result {
                    Ok(server) => {
                        let (read_shut, write_shut) = socket.idle_shut;
                        socket.state = SocketState::Stream(Stream {
                            peer: Some(server),
                            connect_pending: true,
                            read_shut,
                            write_shut,
                            ..Default::default()
                        });
                    }
                    Err(e) => {
                        socket.state = SocketState::Connecting {
                            op: OpId::new(0),
                            waker: Waker::noop().clone(),
                            result: Some(e),
                        };
                    }
                }
                waker.wake();
                clear_connect_timeout(st, client);
                if failed {
                    forget_route(st, client);
                }
                heard(st, client);
                // Established now, when the SYN-ACK arrives.
                let now = st.now;
                if let Some(s) = stream_mut(st, client) {
                    s.counters = Counters::new(now);
                }
                arm_keepalive(st, client);
            }
            _ => {
                // The client gave up or closed: its machine resets the server.
                if let Ok(server) = result {
                    let unix = is_unix(st, server);
                    let after = st.net.closed_route(client, st.now).1;
                    transmit_from(st, client_host, unix, after, Packet::Rst { to: server });
                }
            }
        },
        Packet::Data { from, to, data } => {
            match st.objects.get_mut(&to) {
                Some(Object::Socket(Socket {
                    state: SocketState::Stream(s),
                    ..
                })) => {
                    if s.reset {
                        return;
                    }
                    let len = data.len();
                    s.counters.received(len);
                    s.inbox.extend(data);
                    s.readers.wake_all();
                    // The receiver hears its peer, and its ACK tells the sender
                    // it is alive.
                    heard(st, to);
                    heard(st, from);
                    if let Some(sender) = stream_mut(st, from) {
                        sender.counters.acked(len);
                    }
                }
                Some(Object::Socket(Socket {
                    state: SocketState::Connecting { .. },
                    ..
                })) => {
                    // Data that overtook the handshake is lost; its bytes
                    // leave the sender's buffers.
                    read_by_peer(st, Some(from), data.len());
                }
                _ => {
                    // The receiver is gone: answer with a RST, from its
                    // machine and behind what it sent before it closed.
                    let (closed_host, after) = st.net.closed_route(to, st.now);
                    abort_after_close(st, to, Late::Data);
                    let unix = is_unix(st, from);
                    let host =
                        closed_host.unwrap_or_else(|| st.socket(from).map_or(st.host, |s| s.host));
                    transmit_from(st, host, unix, after, Packet::Rst { to: from });
                }
            }
        }
        Packet::Fin { to, closed } => {
            let unix = is_unix(st, to);
            // A FIN again on close changes nothing; a reset TCP socket is closed.
            if let Some(s) = stream_mut(st, to).filter(|s| unix || !s.reset) {
                let first = !s.eof;
                s.eof = true;
                s.peer_closed |= closed;
                s.readers.wake_all();
                if first {
                    connection_over(st, to);
                }
            } else {
                peer_fin_after_close(st, to);
            }
            heard(st, to);
            // Keep-alive probes in CLOSE_WAIT until closed both ways (`Socket::probing`).
        }
        Packet::Rst { to } => {
            if !break_connection(st, to) {
                abort_after_close(st, to, Late::Reset);
            }
        }
        Packet::Datagram {
            sender,
            from,
            to,
            to_host,
            data,
            tos,
            target,
        } => {
            // A NAT that was rebound passes datagrams to its address on to
            // the socket behind it, and none to the addresses it left or,
            // from other hosts, to the socket's own.
            let (to_host, to) = match &to {
                Addr::Inet(a) => {
                    if let Some((host, inner)) = st.net.nat_in.get(a).copied() {
                        (host, Addr::Inet(inner))
                    } else if st.net.nat_gone.contains(a)
                        || (st.net.nat_out.contains_key(&(to_host, *a))
                            && st.socket(sender).map(|s| s.host).ok() != Some(to_host))
                    {
                        return;
                    } else {
                        (to_host, to)
                    }
                }
                Addr::Unix(_) | Addr::Abstract(_) => (to_host, to),
            };
            let Some(receiver) = target.or_else(|| st.net.lookup(Kind::Dgram, to_host, &to)) else {
                port_unreachable(st, sender, &to);
                return;
            };
            // A `SO_REUSEPORT` group sends a datagram where its program,
            // run on the payload, says, or else keeps each sender on one
            // socket, as Linux hashes the flow.
            let group = st.net.group(receiver);
            // As on Linux, no IP socket takes it when each is connected to
            // another peer.
            if matches!(to, Addr::Inet(_)) && !group.iter().any(|&m| takes_from(st, m, &from)) {
                port_unreachable(st, sender, &to);
                return;
            }
            let receiver = st
                .net
                .steer(receiver, &group, &data)
                .unwrap_or_else(|| group[(flow_hash(&from) % group.len() as u64) as usize]);
            if !takes_from(st, receiver, &from) {
                return;
            }
            if let Ok(Socket {
                state: SocketState::Dgram(d),
                ..
            }) = st.socket_mut(receiver)
            {
                d.inbox.push_back(Received {
                    data,
                    sender,
                    from,
                    to,
                    tos,
                });
                d.readers.wake_all();
            }
        }
    }
}

/// Whether datagram socket `h` takes a datagram `from`: a connected socket
/// only takes datagrams from its peer, as on Linux from any port of it when
/// it was given port 0.
fn takes_from(st: &State, h: SimHandle, from: &Addr) -> bool {
    match st.socket(h).map(|s| s.peer.as_ref()) {
        Ok(Some(Addr::Inet(p))) if p.port() == 0 => {
            matches!(from, Addr::Inet(f) if f.ip() == p.ip())
        }
        Ok(Some(p)) => p == from,
        _ => true,
    }
}

/// No socket takes a datagram `sender` sent `to`: only a sender connected
/// there hears about it, as Linux reports the ICMP port unreachable to the
/// socket that would take a reply.
fn port_unreachable(st: &mut State, sender: SimHandle, to: &Addr) {
    let connected = st.socket(sender).is_ok_and(|s| s.peer.is_some());
    if !connected || !takes_from(st, sender, to) {
        return;
    }
    if let Ok(Socket {
        state: SocketState::Dgram(d),
        ..
    }) = st.socket_mut(sender)
    {
        d.error = Some(libc::ECONNREFUSED);
        d.readers.wake_all();
    }
}

/// What a SYN that no listener takes finds at its destination.
enum Crossing {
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
fn crossing(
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

/// `addr` as a socket of `family` names it: an IPv6 socket names an IPv4
/// address by its IPv4-mapped IPv6 address, as a dual-stack socket does.
pub(super) fn named_by(family: i32, addr: &Addr) -> SockAddr {
    match addr {
        Addr::Inet(SocketAddr::V4(a)) if family == libc::AF_INET6 => SockAddr::from(
            SocketAddr::new(IpAddr::V6(a.ip().to_ipv6_mapped()), a.port()),
        ),
        _ => addr.to_sock(),
    }
}
