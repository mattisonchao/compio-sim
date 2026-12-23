//! Sending and receiving on a socket.

use std::collections::VecDeque;
use std::io::{self, IoSlice};
use std::net::SocketAddr;
use std::task::Poll;
use std::time::Duration;

use compio::driver::op::{RecvFlags, ReturnFlags, SendFlags};
use compio::driver::sim::{OpCx, RecvMeta, SimHandle};
use socket2::SockAddr;

use super::arrive::{named_by, read_by_peer, stream_mut};
use super::bind::{autobind, source_ip};
use super::connect::this_host;
use super::control::recv_control;
use super::log;
use super::multicast::{self, is_many};
use super::packet::transmit;
use super::unix::check_unix_receiver;
use super::waiters;
use super::{Addr, Kind, Packet, Socket, SocketState};
use crate::Stream as RandomStream;
use crate::world::{State, errno};

pub(crate) fn send(
    st: &mut State,
    cx: &mut OpCx<'_>,
    h: SimHandle,
    bufs: &[IoSlice<'_>],
    control: &[u8],
    addr: Option<&SockAddr>,
    flags: SendFlags,
) -> Poll<io::Result<usize>> {
    let poll = poll_send(st, cx, h, bufs, control, addr, flags);
    if poll.is_ready() {
        waiters::done(st, h, cx.id());
    } else {
        waiters::note(st, h, cx.id());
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
    flags: SendFlags,
) -> Poll<io::Result<usize>> {
    // As on Linux, a datagram socket sends no urgent data.
    if flags.bits() & libc::MSG_OOB.cast_unsigned() != 0 && st.socket(h)?.is_datagram() {
        return Poll::Ready(Err(errno(libc::EOPNOTSUPP)));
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
    // A Unix stream takes no destination: Linux refuses one before it
    // looks at the connection.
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
            let dest = match addr {
                Some(a) => {
                    check_length(unix, a)?;
                    socket.check_family(a)?;
                    // As on Linux, a datagram can't be sent to port 0.
                    if a.as_socket().is_some_and(|a| a.port() == 0) {
                        return Err(errno(libc::EINVAL));
                    }
                    let v4_local = matches!(&socket.local, Some(Addr::Inet(SocketAddr::V4(_))));
                    this_host(Addr::from_sock(a)?, v4_local)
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
            if let Addr::Inet(to) = &dest
                && data.len() > max_datagram(to)
            {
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
            // A multicast group or a broadcast address: a copy for each host.
            if let Addr::Inet(d) = &dest
                && is_many(d.ip())
            {
                let tos = st.socket(h)?.send_tos(control);
                return multicast::send(st, h, *d, data, tos);
            }
            // A Unix destination must be a socket that is there.
            if unix {
                check_unix_receiver(st, h, &dest, addr.is_none())?;
            }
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
            transmit(
                st,
                h,
                Packet::Data {
                    from: h,
                    to: peer,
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

/// The largest UDP payload Linux sends to `to` in one datagram: an IP
/// packet's 65535 bytes less the UDP header and, over IPv4, the IP header
/// (IPv6's payload length leaves its header out). Larger fails with
/// `EMSGSIZE`.
fn max_datagram(to: &SocketAddr) -> usize {
    const UDP_HEADER: usize = 8;
    const IPV4_HEADER: usize = 20;
    match to {
        SocketAddr::V4(_) => 65_535 - IPV4_HEADER - UDP_HEADER,
        SocketAddr::V6(_) => 65_535 - UDP_HEADER,
    }
}

/// The error a reset left on stream `h` that no call has reported yet, which
/// the next write returns, as the next read would: `ECONNRESET`, or
/// `ETIMEDOUT` when keep-alive gave up. Writes after it fail with `EPIPE`.
/// A reset after the peer's FIN (CLOSE_WAIT) leaves `EPIPE` too, as on
/// Linux, and a Unix stream whose peer is gone always gives `EPIPE`.
fn unreported_reset(st: &mut State, h: SimHandle, unix: bool) -> Option<i32> {
    let s = stream_mut(st, h)?;
    if unix || !s.reset || s.reset_reported || s.eof || s.write_shut {
        return None;
    }
    s.reset_reported = true;
    Some(if s.timed_out {
        libc::ETIMEDOUT
    } else {
        libc::ECONNRESET
    })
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
    } else {
        waiters::note(st, h, cx.id());
    }
    if let Poll::Ready(Ok(meta)) = &poll
        && !flags.contains(RecvFlags::PEEK)
    {
        log::received(st, h, meta);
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
    // The simulated network sends no urgent data: a stream socket has none
    // to read, which Linux fails with `EINVAL`.
    if flags.bits() & libc::MSG_OOB.cast_unsigned() != 0 && !st.socket(h)?.is_datagram() {
        return Poll::Ready(Err(errno(libc::EINVAL)));
    }
    // As on Linux, a read of a TCP or UDP socket's error queue never waits;
    // the network queues no error there. A Unix socket ignores the flag.
    if flags.bits() & libc::MSG_ERRQUEUE.cast_unsigned() != 0 && !st.socket(h)?.is_unix() {
        return Poll::Ready(Err(errno(libc::EAGAIN)));
    }
    // A stream read returns some of what has arrived, as segments come in:
    // how much is drawn from the seed. With `MSG_WAITALL` it waits until the
    // buffers can be filled, or no more can come, and returns all of it.
    let wait_all = flags.contains(RecvFlags::WAITALL);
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
            if wait_all && !ended && stream.inbox.len() < room {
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
                for buf in bufs.iter_mut() {
                    let take = buf.len().min(limit - n);
                    if copy {
                        copy_from(&stream.inbox, n, &mut buf[..take]);
                    }
                    n += take;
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
            if stream.reset && !stream.reset_reported {
                stream.reset_reported = true;
                let code = if stream.timed_out {
                    libc::ETIMEDOUT
                } else {
                    libc::ECONNRESET
                };
                return Poll::Ready(Err(errno(code)));
            }
            if stream.eof || stream.read_shut || stream.reset {
                return Poll::Ready(Ok(RecvMeta::new(0)));
            }
            // As on Linux, a TCP read of nothing that may wait already has
            // all it asked for; a Unix one waits for data like any other.
            let dontwait = flags.contains(RecvFlags::from_bits_retain(libc::MSG_DONTWAIT as u32));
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

/// Copy the bytes of `inbox` from `start` on into all of `out`.
fn copy_from(inbox: &VecDeque<u8>, start: usize, out: &mut [u8]) {
    let (front, back) = inbox.as_slices();
    let len = out.len();
    if start < front.len() {
        let k = (front.len() - start).min(len);
        out[..k].copy_from_slice(&front[start..start + k]);
        out[k..].copy_from_slice(&back[..len - k]);
    } else {
        let s = start - front.len();
        out.copy_from_slice(&back[s..s + len]);
    }
}
