//! Sending and receiving on a socket.

use std::io::{self, IoSlice};
use std::net::SocketAddr;
use std::task::Poll;
use std::time::Duration;

use compio::driver::op::{RecvFlags, ReturnFlags};
use compio::driver::sim::{OpCx, RecvMeta, SimHandle};
use socket2::SockAddr;

use super::arrive::{named_by, read_by_peer, stream_mut};
use super::bind::{autobind, source_ip};
use super::connect::this_host;
use super::packet::{peer_host, transmit};
use super::socket::recv_control;
use super::unix::unix_receiver;
use super::waiters;
use super::{Addr, Kind, Packet, Socket, SocketState, check_route, link_local};
use crate::Stream as RandomStream;
use crate::world::{State, errno};

pub(crate) fn send(
    st: &mut State,
    cx: &mut OpCx<'_>,
    h: SimHandle,
    bufs: &[IoSlice<'_>],
    control: &[u8],
    addr: Option<&SockAddr>,
) -> Poll<io::Result<usize>> {
    let poll = poll_send(st, cx, h, bufs, control, addr);
    if poll.is_ready() {
        waiters::done(st, h, cx.id());
    }
    poll
}

fn poll_send(
    st: &mut State,
    cx: &mut OpCx<'_>,
    h: SimHandle,
    bufs: &[IoSlice<'_>],
    control: &[u8],
    addr: Option<&SockAddr>,
) -> Poll<io::Result<usize>> {
    // A connect that failed reports its error to the first write.
    if let Some(e) = st.socket_mut(h)?.take_connect_error() {
        return Poll::Ready(Err(e));
    }
    let mut limit = usize::MAX;
    let len: usize = bufs.iter().map(|b| b.len()).sum();
    let socket = st.socket(h)?;
    // A Unix peer shut down for reading takes nothing: the write fails at
    // once (see `send_now`) rather than waiting for room.
    let unix_peer_shut = socket.is_unix()
        && matches!(&socket.state, SocketState::Stream(s) if s.peer.is_some_and(|p| matches!(
            st.socket(p),
            Ok(Socket { state: SocketState::Stream(other), .. }) if other.read_shut
        )));
    if let SocketState::Stream(stream) = &socket.state
        && !(stream.write_shut
            || stream.reset
            || (socket.is_unix() && stream.peer_closed)
            || unix_peer_shut)
        && let Some(peer) = stream.peer
        && len > 0
    {
        // The bytes fit while this socket's send buffer and the peer's
        // receive buffer have room. Like TCP, a write does not trickle into
        // a nearly full pair: it waits until the peer has read enough to
        // free half of it, or all the write needs.
        let rcvbuf = st.socket(peer).map_or_else(
            |_| socket.buffer(libc::SO_RCVBUF),
            |p| p.buffer(libc::SO_RCVBUF),
        );
        let capacity = socket.buffer(libc::SO_SNDBUF) + rcvbuf;
        let room = capacity.saturating_sub(stream.unread);
        if room < len.min(capacity / 2).max(1) {
            if let Some(s) = stream_mut(st, h) {
                s.writers.wait(cx);
            }
            return Poll::Pending;
        }
        limit = room;
    }
    // Copy only what is sent: a large write may be offered many times.
    let mut data = Vec::with_capacity(len.min(limit));
    for buf in bufs {
        let take = buf.len().min(limit - data.len());
        data.extend_from_slice(&buf[..take]);
    }
    Poll::Ready(send_now(st, h, data, control, addr))
}

fn send_now(
    st: &mut State,
    h: SimHandle,
    data: Vec<u8>,
    control: &[u8],
    addr: Option<&SockAddr>,
) -> io::Result<usize> {
    let socket = st.socket(h)?;
    let unix = socket.is_unix();
    // A Unix stream takes no destination: Linux refuses one before the connection.
    if unix && addr.is_some() && socket.kind == Kind::Stream {
        let connected = matches!(socket.state, SocketState::Stream(_));
        return Err(errno(if connected {
            libc::EISCONN
        } else {
            libc::EOPNOTSUPP
        }));
    }
    if let Some(code) = unreported_reset(st, h, unix) {
        return Err(errno(code));
    }
    let socket = st.socket(h)?;
    match &socket.state {
        SocketState::Dgram(_) => {
            // Linux binds an IP datagram socket's port before it looks at
            // the destination, so a send that fails leaves it bound.
            if !unix {
                autobind(st, h, None)?;
            }
            let socket = st.socket(h)?;
            let mut dest = match addr {
                Some(a) => {
                    check_length(unix, a)?;
                    socket.check_family(a)?;
                    // As on Linux, a datagram can't be sent to port 0.
                    if a.as_socket().is_some_and(|a| a.port() == 0) {
                        return Err(errno(libc::EINVAL));
                    }
                    let v4_local = matches!(&socket.local, Some(Addr::Inet(SocketAddr::V4(_))));
                    let named = Addr::from_sock(a)?;
                    check_route(socket, &named)?;
                    match link_local(&named) {
                        Some(0) => return Ok(data.len()), // As Linux: sent nowhere.
                        Some(_) => return Err(errno(libc::ENETUNREACH)),
                        None => this_host(named, v4_local),
                    }
                }
                // With no destination: as on Linux, a Unix socket isn't connected
                // (or, shut down for writing, finds that first), an IP one lacks
                // the address.
                None => socket.peer.clone().ok_or_else(|| {
                    let shut = matches!(&socket.state, SocketState::Dgram(d) if d.write_shut);
                    errno(match (unix, shut) {
                        (true, true) => libc::EPIPE,
                        (true, false) => libc::ENOTCONN,
                        (false, _) => libc::EDESTADDRREQ,
                    })
                })?,
            };
            autobind(st, h, Some(&dest))?;
            if data.len() > max_datagram(st.socket(h)?, &dest) {
                return Err(errno(libc::EMSGSIZE));
            }
            // As on Linux, the send reports, and clears, an error that came
            // back from an earlier datagram, then a shutdown.
            if let SocketState::Dgram(d) = &mut st.socket_mut(h)?.state {
                if let Some(e) = d.error.take() {
                    return Err(errno(e));
                }
                if d.write_shut {
                    return Err(errno(libc::EPIPE));
                }
            }
            // A Unix destination must be a socket that is there, as Linux finds
            // it before it sends, and one connected to another socket takes
            // nothing from this one (`EPERM`).
            let target = if unix {
                Some(unix_receiver(st, h, &mut dest, addr.is_some())?)
            } else {
                None
            };
            let socket = st.socket(h)?;
            let tos = socket.send_tos(control);
            let to_host = st.net.route(socket.host, &dest);
            let from = match (&socket.local, &dest) {
                (local, Addr::Inet(d)) => {
                    let port = match local {
                        Some(Addr::Inet(l)) => l.port(),
                        _ => 0,
                    };
                    let ip = source_ip(&st.net, socket.host, local.as_ref(), d);
                    Addr::Inet(SocketAddr::new(ip, port))
                }
                (local, Addr::Unix(_) | Addr::Abstract(_)) => {
                    local.clone().unwrap_or(Addr::Unix(None))
                }
            };
            // A rebound NAT sends what leaves the machine from its own address.
            let from = match from {
                Addr::Inet(a) if to_host != socket.host => {
                    Addr::Inet(st.net.nat_out.get(&(socket.host, a)).copied().unwrap_or(a))
                }
                other => other,
            };
            let len = data.len();
            transmit(
                st,
                h,
                Packet::Datagram {
                    sender: h,
                    from,
                    to: dest,
                    to_host,
                    data,
                    tos,
                    target,
                },
            );
            Ok(len)
        }
        SocketState::Stream(stream) => {
            if stream.write_shut || stream.reset || (unix && stream.peer_closed) {
                return Err(errno(libc::EPIPE));
            }
            let Some(peer) = stream.peer else {
                return Err(errno(libc::ENOTCONN));
            };
            // As on Linux, a Unix peer shut down for reading takes nothing.
            if unix
                && matches!(
                    st.socket(peer),
                    Ok(Socket {
                        state: SocketState::Stream(other),
                        ..
                    }) if other.read_shut
                )
            {
                return Err(errno(libc::EPIPE));
            }
            // As on Linux, a write of nothing sends nothing: a closed peer
            // has no segment to answer with a RST.
            if data.is_empty() {
                return Ok(0);
            }
            let len = data.len();
            let before = match stream_mut(st, h) {
                Some(s) => {
                    s.unread += len;
                    s.last_arrival
                }
                None => Duration::ZERO,
            };
            // TCP accepts the first write after the peer closed; the closed
            // peer answers it with a RST, which fails the writes after.
            let (from_host, to_host) = (st.socket(h)?.host, peer_host(st, h));
            transmit(
                st,
                h,
                Packet::Data {
                    from: h,
                    from_host,
                    to: peer,
                    to_host,
                    data,
                },
            );
            // The packet's one-way trip, and its ACK's back, if it is on its way:
            // a packet held by a partition leaves the arrival time as it was.
            let now = st.now;
            if let Some(s) = stream_mut(st, h) {
                let moving = s.last_arrival != before && s.last_arrival > now;
                let rtt = moving.then(|| (s.last_arrival - now) * 2);
                s.counters.sent(len, rtt);
            }
            Ok(len)
        }
        // Linux's TCP finds a socket neither connected nor connecting
        // broken (`sk_stream_wait_connect`); a Unix one isn't connected.
        SocketState::Idle | SocketState::Listening { .. } if !unix => Err(errno(libc::EPIPE)),
        _ => Err(errno(libc::ENOTCONN)),
    }
}

/// Checks the length of a datagram's destination: an IP socket needs a
/// whole `sockaddr_in` at least, and a Unix socket a family and a name,
/// else Linux fails the send with `EINVAL`.
fn check_length(unix: bool, addr: &SockAddr) -> io::Result<()> {
    let least = if unix {
        size_of::<libc::sa_family_t>() + 1
    } else {
        size_of::<libc::sockaddr_in>()
    };
    if (addr.len() as usize) < least {
        return Err(errno(libc::EINVAL));
    }
    Ok(())
}

/// The largest datagram Linux sends from `socket` to `dest`, larger failing
/// with `EMSGSIZE`: over UDP an IP packet's 65535 bytes less the UDP header
/// and, over IPv4, the IP header; over a Unix socket the send buffer less 32.
fn max_datagram(socket: &Socket, dest: &Addr) -> usize {
    const UDP_HEADER: usize = 8;
    const IPV4_HEADER: usize = 20;
    match dest {
        Addr::Inet(SocketAddr::V4(_)) => 65_535 - IPV4_HEADER - UDP_HEADER,
        Addr::Inet(SocketAddr::V6(_)) => 65_535 - UDP_HEADER,
        _ => socket.buffer(libc::SO_SNDBUF).saturating_sub(32),
    }
}

/// The error a reset left on stream `h` that no call has reported yet, which
/// the next write returns (see `Stream::reset_error`), even after its own
/// shutdown, as Linux's `sk_stream_error` does. Writes after it fail with
/// `EPIPE`, and a Unix stream whose peer is gone always gives `EPIPE`.
fn unreported_reset(st: &mut State, h: SimHandle, unix: bool) -> Option<i32> {
    let s = stream_mut(st, h)?;
    if unix || !s.reset || s.reset_reported {
        return None;
    }
    s.reset_reported = true;
    Some(s.reset_error(false))
}

pub(crate) fn recv(
    st: &mut State,
    cx: &mut OpCx<'_>,
    h: SimHandle,
    bufs: &mut [&mut [u8]],
    control: &mut [u8],
    flags: RecvFlags,
) -> Poll<io::Result<RecvMeta>> {
    let poll = poll_recv(st, cx, h, bufs, control, flags);
    if poll.is_ready() {
        waiters::done(st, h, cx.id());
    }
    poll
}

fn poll_recv(
    st: &mut State,
    cx: &mut OpCx<'_>,
    h: SimHandle,
    bufs: &mut [&mut [u8]],
    control: &mut [u8],
    flags: RecvFlags,
) -> Poll<io::Result<RecvMeta>> {
    // As on Linux, a read of a TCP or UDP socket's error queue never waits;
    // the network queues no error there. A Unix socket ignores the flag.
    if flags.bits() & libc::MSG_ERRQUEUE.cast_unsigned() != 0 && !st.socket(h)?.is_unix() {
        return Poll::Ready(Err(errno(libc::EAGAIN)));
    }
    // A connect that failed reports its error to the first read, as Linux's
    // `sk_err` (see `Socket::take_connect_error`).
    if let Some(e) = st.socket_mut(h)?.take_connect_error() {
        return Poll::Ready(Err(e));
    }
    // A stream read returns some of what has arrived, as segments come in:
    // how much is drawn from the seed. With `MSG_WAITALL` it returns all that
    // arrived, once it fills the buffers, no more can come, or it may not wait.
    let wait_all = flags.contains(RecvFlags::WAITALL);
    let dontwait = flags.contains(RecvFlags::from_bits_retain(libc::MSG_DONTWAIT as u32));
    // As on Linux, what a Unix stream reads comes from its peer, named; a
    // TCP read names no one.
    let socket = st.socket(h)?;
    let stream_from = match (&socket.peer, socket.is_unix()) {
        (Some(peer), true) if *peer != Addr::Unix(None) => Some(named_by(socket.family, peer)),
        _ => None,
    };
    let ready = match &st.socket(h)?.state {
        SocketState::Stream(stream) => {
            let room: usize = bufs.iter().map(|b| b.len()).sum();
            let ended = stream.eof || stream.read_shut || stream.reset;
            if wait_all && !ended && !dontwait && stream.inbox.len() < room {
                if let Some(s) = stream_mut(st, h) {
                    s.readers.wait(cx);
                }
                return Poll::Pending;
            }
            let ready = stream.inbox.len().min(room);
            if wait_all {
                ready
            } else {
                ready.min(st.config.max_read_chunk.max(1))
            }
        }
        _ => 0,
    };
    let limit = match ready {
        0 | 1 => ready,
        n if wait_all => n,
        n => 1 + st.shared.below(RandomStream::Net, n as u64) as usize,
    };
    let trunc = flags.contains(RecvFlags::TRUNC);
    let socket = st.socket_mut(h)?;
    let family = socket.family;
    let peek = flags.contains(RecvFlags::PEEK);
    let options = &socket.options;
    match &mut socket.state {
        SocketState::Stream(stream) => {
            if !stream.inbox.is_empty() {
                // TCP with `MSG_TRUNC` discards; a Unix stream ignores it.
                let copy = !(trunc && family != libc::AF_UNIX);
                let mut n = 0;
                'fill: for buf in bufs.iter_mut() {
                    for b in buf.iter_mut() {
                        if n == limit {
                            break 'fill;
                        }
                        if copy {
                            *b = stream.inbox[n];
                        }
                        n += 1;
                    }
                }
                if !peek {
                    stream.inbox.drain(..n);
                    let peer = stream.peer;
                    read_by_peer(st, peer, n);
                }
                return Poll::Ready(Ok(RecvMeta {
                    addr: stream_from,
                    ..RecvMeta::new(n)
                }));
            }
            if stream.read_reports_reset(family == libc::AF_UNIX) {
                stream.reset_reported = true;
                let code = stream.reset_error(family == libc::AF_UNIX);
                return Poll::Ready(Err(errno(code)));
            }
            if stream.eof || stream.read_shut || stream.reset {
                return Poll::Ready(Ok(RecvMeta::new(0)));
            }
            // As on Linux, a TCP read of nothing that may wait already has
            // all it asked for; a Unix one waits for data like any other.
            if family != libc::AF_UNIX && !dontwait && bufs.iter().all(|b| b.is_empty()) {
                return Poll::Ready(Ok(RecvMeta::new(0)));
            }
            stream.readers.wait(cx);
            Poll::Pending
        }
        SocketState::Dgram(dgram) => {
            if let Some(e) = dgram.error.take() {
                return Poll::Ready(Err(errno(e)));
            }
            let Some(received) = (if peek {
                dgram.inbox.front().cloned()
            } else {
                dgram.inbox.pop_front()
            }) else {
                // Shut down for reading, a receive that would wait ends with
                // 0 bytes, as on Linux; one that may not wait finds nothing.
                if dgram.read_shut
                    && !flags.contains(RecvFlags::from_bits_retain(libc::MSG_DONTWAIT as u32))
                {
                    return Poll::Ready(Ok(RecvMeta::new(0)));
                }
                dgram.readers.wait(cx);
                return Poll::Pending;
            };
            let data = &received.data;
            let mut n = 0;
            for buf in bufs.iter_mut() {
                let take = (data.len() - n).min(buf.len());
                buf[..take].copy_from_slice(&data[n..n + take]);
                n += take;
            }
            let mut flags = ReturnFlags::empty();
            if n < data.len() {
                flags |= ReturnFlags::TRUNC;
            }
            // With `MSG_TRUNC`, the datagram's whole length, as on Linux.
            let len = if trunc { data.len() } else { n };
            let (control_len, truncated) = recv_control(options, &received, control);
            if truncated {
                flags |= ReturnFlags::CTRUNC;
            }
            Poll::Ready(Ok(RecvMeta {
                len,
                // A Unix sender with no name gives no address, as on Linux.
                addr: match &received.from {
                    Addr::Unix(None) => None,
                    from => Some(named_by(family, from)),
                },
                control_len,
                flags,
            }))
        }
        // A TCP socket that isn't connected but kept a shutdown for reading
        // (see `close::shutdown`) reads the end of the stream, as on Linux.
        SocketState::Idle if family != libc::AF_UNIX && socket.idle_shut.0 => {
            Poll::Ready(Ok(RecvMeta::new(0)))
        }
        // A Unix stream that isn't connected finds the read invalid, as
        // Linux does; TCP isn't connected.
        SocketState::Connecting { .. } | SocketState::Idle | SocketState::Listening { .. } => {
            Poll::Ready(Err(errno(if family == libc::AF_UNIX {
                libc::EINVAL
            } else {
                libc::ENOTCONN
            })))
        }
    }
}
