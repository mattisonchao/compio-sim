//! Random TCP connection failures, and links that stay broken until they
//! are repaired.

use std::collections::BTreeSet;
use std::time::Duration;

use compio::driver::sim::SimHandle;

use super::Packet;
use super::arrive::{stream_mut, wake_writer};
use super::bind::release_port;
use super::faults::links;
use super::packet::transmit_from;
use crate::Stream as RandomStream;
use crate::net::TcpFailure;
use crate::world::{Host, State, errno};

/// Break TCP connections as `failure` says on every link without a setting
/// of its own.
pub(crate) fn set_tcp_failure(st: &mut State, failure: TcpFailure) {
    st.net.faults.tcp_failure = Some(failure);
}

/// Break TCP connections between `a` and `b`, both ways, as `failure` says.
pub(crate) fn set_tcp_failure_between(
    st: &mut State,
    a: &BTreeSet<Host>,
    b: &BTreeSet<Host>,
    failure: TcpFailure,
) {
    let set: Vec<_> = links(a, b).chain(links(b, a)).collect();
    for link in set {
        st.net.faults.tcp_failure_links.insert(link, failure);
    }
}

/// Whether `packet`, a TCP segment about to be sent over `link`, breaks:
/// the link is broken, or the segment draws a failure, which breaks the
/// link both ways for a repair time drawn from the seed. Draws nothing for
/// other packets, within a host, or where the rate is zero.
pub(super) fn breaks(st: &mut State, link: (Host, Host), packet: &Packet) -> bool {
    if link.0 == link.1 || !matches!(packet, Packet::Syn { .. } | Packet::Data { .. }) {
        return false;
    }
    let now = st.now;
    let faults = &st.net.faults;
    if faults.broken.get(&link).is_some_and(|until| *until > now) {
        return true;
    }
    let failure = faults
        .tcp_failure_links
        .get(&link)
        .or(faults.tcp_failure.as_ref())
        .copied()
        .unwrap_or(st.config.tcp_failure);
    if !st.chance(RandomStream::Net, failure.rate) {
        return false;
    }
    let until = now + st.draw(RandomStream::Net, failure.repair);
    if until > now {
        for l in [link, (link.1, link.0)] {
            let end = st.net.faults.broken.entry(l).or_default();
            *end = (*end).max(until);
        }
    }
    true
}

/// Fail the connection of `packet`, a segment that broke on its way to host
/// `dst`: a data segment is lost and both ends are reset; a SYN is answered
/// with a refusal from `dst`.
pub(super) fn fail(st: &mut State, dst: Host, packet: Packet) {
    match packet {
        Packet::Data { from, to, .. } => {
            break_connection(st, from);
            break_connection(st, to);
        }
        Packet::Syn { client, .. } => {
            let refused = Packet::SynAck {
                client,
                result: Err(errno(libc::ECONNREFUSED)),
            };
            transmit_from(st, dst, false, Duration::ZERO, refused);
        }
        _ => {}
    }
}

/// Fail one end of a TCP connection at once, as a RST would: its next
/// call reports `ECONNRESET`, what it had not read is lost, and a port the
/// system picked for it is given back, as when a RST arrives.
pub(super) fn break_connection(st: &mut State, h: SimHandle) {
    if let Some(s) = stream_mut(st, h)
        && !s.reset
    {
        s.reset = true;
        s.peer_closed = true;
        s.inbox.clear();
        s.readers.wake_all();
        wake_writer(s);
        release_port(st, h);
    }
}
