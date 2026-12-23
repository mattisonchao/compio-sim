//! Random TCP connection failures, and links that stay broken until they
//! are repaired.

use std::collections::BTreeSet;
use std::time::Duration;

use compio::driver::sim::SimHandle;

use super::Packet;
use super::arrive::{self, stream_mut};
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
        Packet::Syn {
            client, attempt, ..
        } => {
            // The refusal answers the attempt that sent the SYN.
            let refused = Packet::SynAck {
                client,
                attempt,
                result: Err(errno(libc::ECONNREFUSED)),
            };
            transmit_from(st, dst, false, Duration::ZERO, refused);
        }
        _ => {}
    }
}

/// Fail one end of a TCP connection at once, for `net::reset` and random
/// failures: what it had not read is lost, then it breaks as when a RST
/// arrives (its next call reports `ECONNRESET`, and a port the system picked
/// and an address a route chose are given back).
pub(super) fn break_connection(st: &mut State, h: SimHandle) {
    if let Some(s) = stream_mut(st, h)
        && !s.reset
    {
        s.inbox.clear();
        arrive::break_connection(st, h);
    }
}

/// The error a reset left on stream `h` that no call has reported yet, which
/// the next write returns, as the next read would: `ECONNRESET`, or
/// `ETIMEDOUT` when keep-alive gave up. Writes after it fail with `EPIPE`.
/// A reset after the peer's FIN (CLOSE_WAIT) leaves `EPIPE` too, as on
/// Linux, and a Unix stream whose peer is gone always gives `EPIPE`.
pub(super) fn unreported_reset(st: &mut State, h: SimHandle, unix: bool) -> Option<i32> {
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
