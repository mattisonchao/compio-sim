//! Putting packets on the network, through the faults on their link.

use std::fmt::{self, Write as _};
use std::time::Duration;

use compio::driver::sim::SimHandle;

use super::arrive::arrive;
use super::failure::{breaks, fail};
use super::latency::delay;
use super::log::{self, Reason};
use super::{Addr, Flight, Packet, Socket, SocketState};
use crate::Stream as RandomStream;
use crate::world::{Event, Host, Object, State};

/// A hash of a sender's address that is the same in every run: FNV-1a of
/// its `Debug` form, hashed as it is written rather than built as a string.
pub(super) fn flow_hash(from: &Addr) -> u64 {
    let mut hash = Fnv(0xcbf2_9ce4_8422_2325);
    write!(hash, "{from:?}").expect("hashing a formatted address can't fail");
    hash.0
}

/// FNV-1a over the bytes written to it.
struct Fnv(u64);

impl fmt::Write for Fnv {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        self.0 = s.bytes().fold(self.0, |h, b| {
            (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3)
        });
        Ok(())
    }
}

/// Send a packet from socket `from`. A stream's packets arrive in the order
/// they were sent; so do a socket's datagrams, unless reordering is on.
pub(super) fn transmit(st: &mut State, from: SimHandle, packet: Packet) {
    let (src, unix, after) = match st.objects.find(&from) {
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

/// The host a packet is for, if its socket still exists.
fn dest_host(st: &State, packet: &Packet) -> Option<Host> {
    match packet {
        Packet::Syn { to_host, .. } | Packet::Datagram { to_host, .. } => Some(*to_host),
        // A SYN-ACK goes back to the client's machine, its socket gone or not.
        Packet::SynAck { client_host, .. } => Some(*client_host),
        Packet::Data { to, .. } | Packet::Fin { to, .. } | Packet::Rst { to } => st
            .socket(*to)
            .ok()
            .map(|s| s.host)
            .or_else(|| st.net.closing_host(*to)),
    }
}

/// Send a packet from host `src` that arrives no earlier than `after`, and
/// return when it arrives (`after` if it does not). A Unix socket packet is
/// local to the kernel: it arrives at once.
///
/// The faults of the link apply here, to packets as they are sent: a TCP
/// segment may break its connection; a
/// partition holds stream packets until it heals and drops datagrams; a
/// hold queues what survives loss until it is released; a clogged link
/// delays delivery until the clog ends; extra latency adds to the drawn
/// one; datagrams may be lost, duplicated or reordered. Packets already on
/// their way are not affected.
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
    let dst = dest_host(st, &packet).unwrap_or(src);
    let link = (src, dst);
    // A TCP segment may break its connection as it leaves.
    if breaks(st, link, &packet) {
        log::broken(st, link, &packet);
        fail(st, dst, packet);
        return after;
    }
    let datagram = matches!(packet, Packet::Datagram { .. });
    let flight = new_flight(st, link, packet);
    log::sent(st, &flight);
    if src != dst && st.net.faults.blocked.contains(&link) {
        // TCP retransmits until the link heals; a datagram is gone.
        if datagram {
            log::dropped(st, &flight, Reason::Partition);
        } else {
            log::held(st, &flight, Reason::Partition);
            st.net.faults.held.push(flight);
        }
        return after;
    }
    if datagram && st.lose_datagram() {
        log::dropped(st, &flight, Reason::Loss);
        return after;
    }
    if src != dst && st.net.faults.holding.contains(&link) {
        log::held(st, &flight, Reason::Hold);
        st.net.faults.on_hold.push(flight);
        return after;
    }
    let faults = &st.net.faults;
    let extra = faults.latency.get(&link).copied().unwrap_or_default();
    let clogged = faults.clogged.get(&link).copied().unwrap_or_default();
    let floor = faults.floor.get(&link).copied().unwrap_or_default();
    let (reorder, duplicate) = (faults.udp_reorder, faults.udp_duplicate);
    let at = (st.now + delay(st, link) + extra).max(clogged).max(floor);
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
        } = &flight.packet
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
        let copy = new_flight(st, link, copy);
        log::duplicated(st, &copy);
        let at = (st.now + delay(st, link) + extra).max(clogged).max(floor);
        st.schedule(at, Event::Net(copy));
    }
    if reordered {
        // It keeps the time it drew, ahead of or behind the socket's other
        // datagrams, and does not hold back the ones after it.
        st.schedule(at, Event::Net(flight));
        return after;
    }
    let at = at.max(after);
    st.schedule(at, Event::Net(flight));
    let last = st.net.faults.last.entry(link).or_default();
    *last = (*last).max(at);
    at
}

/// `packet`, sent now over `link`, with the next id.
fn new_flight(st: &mut State, link: (Host, Host), packet: Packet) -> Flight {
    st.net.faults.last_flight += 1;
    Flight {
        packet,
        link,
        sent: st.now,
        id: st.net.faults.last_flight,
    }
}

/// Put `flight` in `queue` in the order packets were sent, so that a
/// stream's packets keep their order when they move from one fault's queue
/// to another's.
pub(super) fn enqueue(queue: &mut Vec<Flight>, flight: Flight) {
    let at = queue.partition_point(|f| f.id < flight.id);
    queue.insert(at, flight);
}

/// Send the packets a partition held on `link`, or on every link, in the
/// order they were sent, after everything already on its way over the link.
/// A packet whose link is still held by [`net::hold`](crate::net::hold)
/// waits for its release instead.
pub(super) fn release(st: &mut State, link: Option<(Host, Host)>) {
    let held = std::mem::take(&mut st.net.faults.held);
    let mut keep = Vec::new();
    for flight in held {
        let l = flight.link;
        if link.is_some_and(|link| link != l) || st.net.faults.blocked.contains(&l) {
            keep.push(flight);
        } else if st.net.faults.holding.contains(&l) {
            enqueue(&mut st.net.faults.on_hold, flight);
        } else {
            send_healed(st, flight);
        }
    }
    st.net.faults.held.extend(keep);
}

/// Send a packet a partition held, at once, after everything already on its
/// way over its link.
pub(super) fn send_healed(st: &mut State, flight: Flight) {
    log::released(st, &flight);
    let l = flight.link;
    let faults = &mut st.net.faults;
    let at = faults.last.get(&l).copied().unwrap_or_default().max(st.now);
    faults.floor.insert(l, at);
    faults.last.insert(l, at);
    st.schedule(at, Event::Net(flight));
}
