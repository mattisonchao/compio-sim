//! Injecting network faults: partitions, clogs, latency, resets and NAT
//! rebinding.

use std::collections::BTreeSet;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::time::Duration;

use compio::driver::sim::SimHandle;

use super::arrive::{break_connection, stream_mut};
use super::packet::release;
use super::{Addr, EPHEMERAL_PORTS, Kind, Net, Socket, SocketState, Stream};
use crate::Stream as RandomStream;
use crate::world::{Host, Object, State};

/// Every link from a host of `a` to a different host of `b`.
fn links<'a>(
    a: &'a BTreeSet<Host>,
    b: &'a BTreeSet<Host>,
) -> impl Iterator<Item = (Host, Host)> + 'a {
    a.iter()
        .flat_map(move |x| b.iter().map(move |y| (*x, *y)))
        .filter(|(x, y)| x != y)
}

/// Cut the links from `a` to `b`; with `both`, also from `b` to `a`.
pub(crate) fn partition(st: &mut State, a: &BTreeSet<Host>, b: &BTreeSet<Host>, both: bool) {
    let mut cut: Vec<_> = links(a, b).collect();
    if both {
        cut.extend(links(b, a));
    }
    st.net.faults.blocked.extend(cut);
}

/// Restore the links between `a` and `b`, both ways, and send what they held.
pub(crate) fn heal(st: &mut State, a: &BTreeSet<Host>, b: &BTreeSet<Host>) {
    let healed: Vec<_> = links(a, b).chain(links(b, a)).collect();
    for link in healed {
        if st.net.faults.blocked.remove(&link) {
            release(st, Some(link));
        }
    }
}

/// Remove every network fault: partitions heal, clogs and extra latency end,
/// and datagrams are lost as configured and never duplicated or reordered.
pub(crate) fn heal_all(st: &mut State) {
    let faults = &mut st.net.faults;
    faults.blocked.clear();
    faults.clogged.clear();
    faults.latency.clear();
    faults.udp_loss = None;
    faults.udp_duplicate = 0.0;
    faults.udp_reorder = 0.0;
    faults.cancelled_accept_lands = None;
    release(st, None);
}

/// Hold what is sent between `a` and `b`, both ways, until `until`.
pub(crate) fn clog(st: &mut State, a: &BTreeSet<Host>, b: &BTreeSet<Host>, until: Duration) {
    let clogged: Vec<_> = links(a, b).chain(links(b, a)).collect();
    for link in clogged {
        let end = st.net.faults.clogged.entry(link).or_default();
        *end = (*end).max(until);
    }
}

/// Add `extra` to the latency between `a` and `b`, both ways; zero removes
/// it.
pub(crate) fn add_latency(st: &mut State, a: &BTreeSet<Host>, b: &BTreeSet<Host>, extra: Duration) {
    let slowed: Vec<_> = links(a, b).chain(links(b, a)).collect();
    for link in slowed {
        if extra.is_zero() {
            st.net.faults.latency.remove(&link);
        } else {
            st.net.faults.latency.insert(link, extra);
        }
    }
}

/// Set the probabilities that a datagram is duplicated or reordered.
pub(crate) fn set_udp_faults(st: &mut State, duplicate: Option<f64>, reorder: Option<f64>) {
    if let Some(p) = duplicate {
        st.net.faults.udp_duplicate = p;
    }
    if let Some(p) = reorder {
        st.net.faults.udp_reorder = p;
    }
}

/// Reset every TCP connection between a host of `a` and a host of `b`: both
/// ends fail with `ECONNRESET`, and what they had not read is lost.
pub(crate) fn reset(st: &mut State, a: &BTreeSet<Host>, b: &BTreeSet<Host>) {
    let ends: Vec<(SimHandle, Host, SimHandle)> = st
        .objects
        .iter()
        .filter_map(|(h, o)| match o {
            Object::Socket(Socket {
                host,
                state:
                    SocketState::Stream(Stream {
                        peer: Some(peer), ..
                    }),
                ..
            }) => Some((*h, *host, *peer)),
            _ => None,
        })
        .collect();
    for (h, host, peer) in ends {
        let Some(peer_host) = st.socket(peer).ok().map(|s| s.host) else {
            continue;
        };
        let between = (a.contains(&host) && b.contains(&peer_host))
            || (b.contains(&host) && a.contains(&peer_host));
        if !between || host == peer_host {
            continue;
        }
        // What it had not read is lost; then it breaks as when an RST
        // arrives.
        if let Some(s) = stream_mut(st, h)
            && !s.reset
        {
            s.inbox.clear();
            break_connection(st, h);
        }
    }
}

/// Rebinds the NAT in front of `hosts`, as when a mapping expires or a
/// carrier-grade NAT moves a flow: every UDP socket of theirs whose port
/// the system picked (a client's), bound to a non-loopback address, sends
/// from a new port from now on, drawn from the seed, and with `address`
/// from a new address too. Datagrams to the new
/// address reach the socket; datagrams to the address it had before are
/// lost, and so are datagrams from other hosts to its own address.
pub(crate) fn rebind_nat(st: &mut State, hosts: &BTreeSet<Host>, address: bool) {
    let sources: Vec<(Host, SocketAddr)> = st
        .net
        .bound
        .iter()
        .filter(|((kind, host, _), h)| {
            *kind == Kind::Dgram && hosts.contains(host) && st.net.picked_port.contains(h)
        })
        .flat_map(|((_, host, addr), h)| {
            let Addr::Inet(a) = addr else {
                return Vec::new();
            };
            if a.ip().is_loopback() {
                return Vec::new();
            }
            // A socket bound to a wildcard sends from its machine's address
            // of each family it has.
            let ips = if !a.ip().is_unspecified() {
                vec![a.ip()]
            } else if a.is_ipv4() {
                vec![st.net.host_ip(*host, true)]
            } else if st.net.dual_stack.contains(h) {
                vec![st.net.host_ip(*host, false), st.net.host_ip(*host, true)]
            } else {
                vec![st.net.host_ip(*host, false)]
            };
            ips.into_iter()
                .map(|ip| (*host, SocketAddr::new(ip, a.port())))
                .collect()
        })
        .collect();
    for (host, inner) in sources {
        let old = st.net.nat_out.get(&(host, inner)).copied().unwrap_or(inner);
        let ip = if address {
            let ip = nat_address(&mut st.net, inner.is_ipv4());
            st.net.machines.insert(ip, host);
            ip
        } else {
            old.ip()
        };
        let span = u64::from(EPHEMERAL_PORTS.end() - EPHEMERAL_PORTS.start()) + 1;
        let outer = loop {
            let port = EPHEMERAL_PORTS.start() + st.shared.below(RandomStream::Net, span) as u16;
            let outer = SocketAddr::new(ip, port);
            let taken = outer == old
                || st.net.nat_in.contains_key(&outer)
                || st.net.in_use(Kind::Dgram, host, &Addr::Inet(outer), false);
            if !taken {
                break outer;
            }
        };
        st.net.nat_in.remove(&old);
        if old != inner {
            st.net.nat_gone.insert(old);
        }
        st.net.nat_gone.remove(&outer);
        st.net.nat_in.insert(outer, (host, inner));
        st.net.nat_out.insert((host, inner), outer);
    }
}

/// A new address for a NAT to send from: from `100.64.0.0/10`, the range
/// carrier-grade NATs use, or `fd00:0:0:0:ffff::/80`.
fn nat_address(net: &mut Net, v4: bool) -> IpAddr {
    net.nat_addresses += 1;
    let n = net.nat_addresses;
    if v4 {
        IpAddr::V4(Ipv4Addr::from(0x6440_0000 | (n & 0x003f_ffff)))
    } else {
        let [_, _, hi, lo] = n.to_be_bytes().map(u16::from);
        IpAddr::V6(Ipv6Addr::new(0xfd00, 0, 0, 0, 0xffff, 0, hi, lo))
    }
}

/// `host` lost power: the stream packets held from it are gone, those a
/// partition held and those waiting for a machine with no power to boot.
/// They stood for the retransmissions its sockets would make, and nothing
/// retransmits on a machine without power. What was already on its way
/// still arrives.
pub(crate) fn drop_held_from(st: &mut State, host: Host) {
    st.net.faults.held.retain(|((src, _), _)| *src != host);
    st.net.unpowered.retain(|(_, src, _)| *src != host);
}
