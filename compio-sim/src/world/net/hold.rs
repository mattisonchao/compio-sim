//! Holding links until they are released, and the view of what is on the
//! network.

use std::collections::BTreeSet;
use std::net::SocketAddr;

use compio::driver::sim::SimHandle;

use super::faults::links;
use super::latency::delay;
use super::log::{self, Reason};
use super::packet::enqueue;
use super::{Addr, Flight, Packet};
use crate::net::{InFlight, MessageId, Protocol};
use crate::world::{Event, Host, State};

/// Hold the links from `a` to `b`, and with `both` from `b` to `a` too:
/// what is sent over them from now on waits for [`release_hold`].
pub(crate) fn hold(st: &mut State, a: &BTreeSet<Host>, b: &BTreeSet<Host>, both: bool) {
    let mut held: Vec<_> = links(a, b).collect();
    if both {
        held.extend(links(b, a));
    }
    st.net.faults.holding.extend(held);
}

/// Stop holding the links between `a` and `b`, both ways, and send what
/// they held in the order it was sent.
pub(crate) fn release_hold(st: &mut State, a: &BTreeSet<Host>, b: &BTreeSet<Host>) {
    let released: BTreeSet<_> = links(a, b).chain(links(b, a)).collect();
    for link in &released {
        st.net.faults.holding.remove(link);
    }
    let queued = std::mem::take(&mut st.net.faults.on_hold);
    let mut keep = Vec::new();
    for flight in queued {
        if released.contains(&flight.link) {
            send_released(st, flight);
        } else {
            keep.push(flight);
        }
    }
    st.net.faults.on_hold = keep;
}

/// Send a packet a hold kept, as if it were sent now: after a fresh
/// latency, and after everything already on its way over its link. A
/// partition of the link applies as it would to a packet sent now: it
/// holds a stream packet and drops a datagram. The datagram already
/// survived loss when it was sent, and is neither duplicated nor reordered.
pub(super) fn send_released(st: &mut State, flight: Flight) {
    let link = flight.link;
    if st.net.faults.blocked.contains(&link) {
        if matches!(flight.packet, Packet::Datagram { .. }) {
            log::dropped(st, &flight, Reason::Partition);
        } else {
            log::held(st, &flight, Reason::Partition);
            enqueue(&mut st.net.faults.held, flight);
        }
        return;
    }
    log::released(st, &flight);
    let faults = &st.net.faults;
    let extra = faults.latency.get(&link).copied().unwrap_or_default();
    let clogged = faults.clogged.get(&link).copied().unwrap_or_default();
    let floor = faults.floor.get(&link).copied().unwrap_or_default();
    let last = faults.last.get(&link).copied().unwrap_or_default();
    let at = (st.now + delay(st, link) + extra)
        .max(clogged)
        .max(floor)
        .max(last);
    st.net.faults.floor.insert(link, at);
    st.net.faults.last.insert(link, at);
    st.schedule(at, Event::Net(flight));
}

/// Drop the held datagram `id`. Returns whether there was one.
pub(crate) fn drop_held(st: &mut State, id: MessageId) -> bool {
    let on_hold = &mut st.net.faults.on_hold;
    let found = on_hold
        .iter()
        .position(|f| f.id == id.0 && matches!(f.packet, Packet::Datagram { .. }));
    let Some(i) = found else { return false };
    let flight = on_hold.remove(i);
    log::dropped(st, &flight, Reason::DropHeld);
    true
}

/// `host` lost power: what its holds kept from it is gone, since it waited
/// at the machine's edge of the link (TCP has no one left to retransmit).
pub(crate) fn drop_held_from(st: &mut State, host: Host) {
    let (lost, kept): (Vec<Flight>, Vec<Flight>) = std::mem::take(&mut st.net.faults.on_hold)
        .into_iter()
        .partition(|f| f.link.0 == host);
    st.net.faults.on_hold = kept;
    for flight in &lost {
        log::dropped(st, flight, Reason::PowerOff);
    }
}

/// Every packet sent over a link between a host of `a` and a host of `b`,
/// either way, that has not arrived yet, in the order it was sent.
pub(crate) fn in_flight(st: &State, a: &BTreeSet<Host>, b: &BTreeSet<Host>) -> Vec<InFlight> {
    let between: BTreeSet<_> = links(a, b).chain(links(b, a)).collect();
    let faults = &st.net.faults;
    let on_way = st.events.values().filter_map(|e| match e {
        Event::Net(f) => Some((f, false)),
        _ => None,
    });
    let held = faults.held.iter().chain(&faults.on_hold).map(|f| (f, true));
    let mut found: Vec<InFlight> = on_way
        .chain(held)
        .filter(|(f, _)| between.contains(&f.link))
        .map(|(f, held)| describe(st, f, held))
        .collect();
    found.sort_by_key(|m| m.id);
    found
}

pub(super) fn describe(st: &State, flight: &Flight, held: bool) -> InFlight {
    let mut message = describe_packet(st, &flight.packet, flight.link);
    message.id = MessageId(flight.id);
    message.sent = flight.sent;
    message.held = held;
    message
}

/// `packet`, sent now over `link`, before it has an id (id 0).
pub(super) fn describe_packet(st: &State, packet: &Packet, link: (Host, Host)) -> InFlight {
    let (source, destination) = endpoints(st, packet);
    let (protocol, len) = match packet {
        Packet::Datagram { data, .. } => (Protocol::Udp, data.len()),
        Packet::Data { data, .. } => (Protocol::Tcp, data.len()),
        Packet::Syn { .. } | Packet::SynAck { .. } | Packet::Fin { .. } | Packet::Rst { .. } => {
            (Protocol::Tcp, 0)
        }
    };
    InFlight {
        id: MessageId(0),
        protocol,
        from: link.0.machine(),
        to: link.1.machine(),
        source,
        destination,
        len,
        sent: st.now,
        held: false,
    }
}

fn inet(addr: Option<&Addr>) -> Option<SocketAddr> {
    match addr {
        Some(Addr::Inet(a)) => Some(*a),
        _ => None,
    }
}

/// The addresses a packet goes from and to, as far as its sockets still
/// know them.
fn endpoints(st: &State, packet: &Packet) -> (Option<SocketAddr>, Option<SocketAddr>) {
    // A socket's own address and its peer's.
    let ends = |h: SimHandle| {
        st.socket(h)
            .ok()
            .map(|s| (inet(s.local.as_ref()), inet(s.peer.as_ref())))
    };
    let towards = |h: SimHandle| ends(h).map(|(local, peer)| (peer, local));
    match packet {
        Packet::Syn { from, to, .. } | Packet::Datagram { from, to, .. } => {
            Some((inet(Some(from)), inet(Some(to))))
        }
        Packet::Data { from, to, .. } => ends(*from).or_else(|| towards(*to)),
        Packet::SynAck { client: to, .. } | Packet::Fin { to, .. } | Packet::Rst { to } => {
            towards(*to)
        }
    }
    .unwrap_or_default()
}
