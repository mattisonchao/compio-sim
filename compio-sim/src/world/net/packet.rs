//! Putting packets on the network, through the faults on their link.

use std::time::Duration;

use compio::driver::sim::SimHandle;

use super::arrive::arrive;
use super::{Addr, Packet, Socket, SocketState};
use crate::Stream as RandomStream;
use crate::world::{Event, Host, Object, State};

/// A hash of a sender's address that is the same in every run.
pub(super) fn flow_hash(from: &Addr) -> u64 {
    format!("{from:?}")
        .bytes()
        .fold(0xcbf2_9ce4_8422_2325, |h, b| {
            (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3)
        })
}

/// Send a packet from socket `from`. A stream's packets arrive in the order
/// they were sent; so do a socket's datagrams, unless reordering is on.
pub(super) fn transmit(st: &mut State, from: SimHandle, packet: Packet) {
    let (src, unix, after) = match st.objects.get(&from) {
        Some(Object::Socket(s)) => (
            s.host,
            s.is_unix(),
            match &s.state {
                SocketState::Stream(x) => x.last_arrival,
                SocketState::Dgram(d) => d.last_arrival,
                _ => Duration::ZERO,
            },
        ),
        _ => (st.host, false, Duration::ZERO),
    };
    let at = transmit_from(st, src, unix, after, packet);
    match st.socket_mut(from).map(|s| &mut s.state) {
        Ok(SocketState::Stream(s)) => s.last_arrival = at,
        Ok(SocketState::Dgram(d)) => d.last_arrival = at,
        _ => {}
    }
}

pub(super) fn is_unix(st: &State, h: SimHandle) -> bool {
    st.socket(h).is_ok_and(Socket::is_unix)
}

/// The host a packet is for: each carries it, so that the link applies
/// whether or not the receiving socket still exists.
pub(super) fn dest_host(packet: &Packet) -> Host {
    match packet {
        Packet::Syn { to_host, .. }
        | Packet::Datagram { to_host, .. }
        | Packet::Data { to_host, .. }
        | Packet::Fin { to_host, .. }
        | Packet::Rst { to_host, .. } => *to_host,
        // A SYN-ACK goes back to the client's machine, its socket gone or not.
        Packet::SynAck { client_host, .. } => *client_host,
    }
}

/// The machine a stream packet comes from; a datagram has none here.
pub(super) fn src_host(packet: &Packet) -> Option<Host> {
    match packet {
        Packet::Syn { from_host, .. }
        | Packet::Data { from_host, .. }
        | Packet::Fin { from_host, .. }
        | Packet::Rst { from_host, .. } => Some(*from_host),
        // A SYN-ACK comes from the server's machine.
        Packet::SynAck { server_host, .. } => Some(*server_host),
        Packet::Datagram { .. } => None,
    }
}

/// The machine of the peer of `h`, a connected stream socket, which its
/// packets go to whether or not the peer's socket still exists.
pub(super) fn peer_host(st: &State, h: SimHandle) -> Host {
    match st.socket(h).map(|s| &s.state) {
        Ok(SocketState::Stream(s)) => s.peer_host.expect(PEER_HOST),
        _ => panic!("compio-sim: a packet to the peer of {h:?}, not a connected stream"),
    }
}

/// Every simulated stream with a peer learns its machine in its handshake
/// (`socketpair` makes kernel sockets, not simulated ones).
pub(super) const PEER_HOST: &str = "compio-sim: a connected stream knows its peer's machine";

/// Send a packet from host `src` that arrives no earlier than `after`, and
/// return when it arrives (`after` if it does not). A Unix socket packet is
/// local to the kernel: it arrives at once.
///
/// The faults of the link apply here, to packets as they are sent: a
/// partition holds stream packets until it heals and drops datagrams; a
/// clogged link delays delivery until the clog ends; extra latency adds to
/// the drawn one; datagrams may be lost, duplicated or reordered. Packets
/// already on their way are not affected.
pub(super) fn transmit_from(
    st: &mut State,
    src: Host,
    unix: bool,
    after: Duration,
    packet: Packet,
) -> Duration {
    if unix {
        arrive(st, packet);
        return st.now;
    }
    if let Packet::Datagram { data, .. } = &packet {
        st.net.digest_datagram(data);
    }
    let dst = dest_host(&packet);
    let link = (src, dst);
    let datagram = matches!(packet, Packet::Datagram { .. });
    if src != dst && st.net.faults.blocked.contains(&link) {
        // TCP retransmits until the link heals; a datagram is gone.
        if !datagram {
            st.net.faults.held.push((link, packet));
        }
        return after;
    }
    if datagram && st.lose_datagram() {
        return after;
    }
    let faults = &st.net.faults;
    let extra = faults.latency.get(&link).copied().unwrap_or_default();
    let clogged = faults.clogged.get(&link).copied().unwrap_or_default();
    let floor = faults.floor.get(&link).copied().unwrap_or_default();
    let (reorder, duplicate) = (faults.udp_reorder, faults.udp_duplicate);
    let at = (st.now + st.net_delay() + extra).max(clogged).max(floor);
    let reordered = datagram && st.chance(RandomStream::Net, reorder);
    if datagram
        && st.chance(RandomStream::Net, duplicate)
        && let Packet::Datagram {
            sender,
            from,
            to,
            to_host,
            data,
            tos,
            target,
        } = &packet
    {
        let copy = Packet::Datagram {
            sender: *sender,
            from: from.clone(),
            to: to.clone(),
            to_host: *to_host,
            data: data.clone(),
            tos: *tos,
            target: *target,
        };
        let at = (st.now + st.net_delay() + extra).max(clogged).max(floor);
        st.schedule(at, Event::Net(copy));
    }
    if reordered {
        // It keeps the time it drew, ahead of or behind the socket's other
        // datagrams, and does not hold back the ones after it.
        st.schedule(at, Event::Net(packet));
        return after;
    }
    let at = at.max(after);
    st.schedule(at, Event::Net(packet));
    let last = st.net.faults.last.entry(link).or_default();
    *last = (*last).max(at);
    at
}

/// Send the packets a partition held on `link`, or on every link, in the
/// order they were sent, after everything already on its way over the link.
pub(super) fn release(st: &mut State, link: Option<(Host, Host)>) {
    let held = std::mem::take(&mut st.net.faults.held);
    let (now, mut keep) = (st.now, Vec::new());
    for (l, packet) in held {
        if link.is_some_and(|link| link != l) || st.net.faults.blocked.contains(&l) {
            keep.push((l, packet));
            continue;
        }
        // A machine with no power takes it behind what it already waits
        // for: see `power_back`.
        if st.net.down.contains(&l.1) {
            st.net.unpowered.push((l.1, l.0, packet));
            continue;
        }
        let faults = &mut st.net.faults;
        let at = faults.last.get(&l).copied().unwrap_or_default().max(now);
        faults.floor.insert(l, at);
        faults.last.insert(l, at);
        st.schedule(at, Event::Net(packet));
    }
    st.net.faults.held.extend(keep);
}

/// `host` booted: the stream packets that reached it while it had no power
/// arrive now, in the order they came, as the senders' retransmissions
/// would.
pub(crate) fn power_back(st: &mut State, host: Host) {
    let (now, mut keep) = (st.now, Vec::new());
    for (h, src, packet) in std::mem::take(&mut st.net.unpowered) {
        if h == host {
            st.schedule(now, Event::Net(packet));
        } else {
            keep.push((h, src, packet));
        }
    }
    st.net.unpowered = keep;
}
