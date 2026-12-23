//! UDP multicast and broadcast: group membership, sending one datagram to
//! many hosts, and delivering it to every socket on a host that takes it.
//!
//! Each datacenter is one IPv4 subnet, `10.<dc>.0.0/16`, and the code
//! outside any process sits on datacenter 0's. A broadcast to
//! `255.255.255.255` reaches every host on the sender's subnet, and one to
//! `10.<dc>.255.255` every host on that datacenter's. A multicast datagram
//! reaches the hosts with a member of its group: only the sender's with a
//! TTL (hop limit) of 0, those on its subnet with 1, the default, and every
//! host with more. The sender's own host gets a copy of a broadcast, and of
//! a multicast datagram unless `IP_MULTICAST_LOOP` is off.

use std::collections::BTreeSet;
use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::time::Duration;

use compio::driver::sim::SimHandle;

use super::arrive::takes_from;
use super::bind::source_ip;
use super::log::{self, Reason};
use super::packet::transmit_from;
use super::socket::option_int;
use super::{Addr, Kind, Packet, Received, Socket, SocketState};
use crate::world::{Host, State, errno};

/// Linux's `IPV6_MULTICAST_ALL`, which libc lacks: whether a socket takes
/// an IPv6 group that another socket of its host joined, as
/// `IP_MULTICAST_ALL` decides for an IPv4 group.
pub(super) const IPV6_MULTICAST_ALL: i32 = 29;

/// The IPv4 groups a socket may join, Linux's default
/// `net.ipv4.igmp_max_memberships`; one more fails with `ENOBUFS`.
const MAX_IPV4_GROUPS: usize = 20;

/// Whether `ip` is a multicast group or a broadcast address, which a
/// datagram reaches many sockets through.
pub(super) fn is_many(ip: IpAddr) -> bool {
    ip.is_multicast() || is_broadcast(ip)
}

/// Whether `ip` is the limited broadcast address or a datacenter's subnet
/// broadcast address.
pub(super) fn is_broadcast(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let [a, _, c, d] = v4.octets();
            v4.is_broadcast() || (a == 10 && c == 255 && d == 255)
        }
        IpAddr::V6(_) => false,
    }
}

/// The subnet of `host`: the second octet of its IPv4 address.
fn subnet(st: &State, host: Host) -> u8 {
    match st.net.host_ip(host, true) {
        IpAddr::V4(v4) => v4.octets()[1],
        IpAddr::V6(_) => 0,
    }
}

/// Every host of the network: the machines and the code outside any
/// process.
fn all_hosts(st: &State) -> BTreeSet<Host> {
    let mut hosts: BTreeSet<Host> = st.net.machine_hosts().collect();
    hosts.insert(Host::ROOT);
    hosts
}

/// `IP_ADD_MEMBERSHIP` and `IP_DROP_MEMBERSHIP` (`ip_mreq` or `ip_mreqn`),
/// and `IPV6_ADD_MEMBERSHIP` and `IPV6_DROP_MEMBERSHIP` (`ipv6_mreq`), with
/// Linux's errors: `EPROTO` on a TCP socket, `EINVAL` for a short value or
/// an address that is no group, `EADDRINUSE` to join a group twice and
/// `EADDRNOTAVAIL` to leave one not joined, and `ENOBUFS` to join
/// more than 20 IPv4 groups.
pub(super) fn membership(
    st: &mut State,
    h: SimHandle,
    level: i32,
    name: i32,
    value: &[u8],
) -> io::Result<()> {
    let socket = st.socket(h)?;
    if socket.kind == Kind::Stream {
        return Err(errno(libc::EPROTO));
    }
    if socket.is_unix() || (level == libc::IPPROTO_IPV6 && socket.family != libc::AF_INET6) {
        return Err(errno(libc::ENOPROTOOPT));
    }
    let group = if level == libc::IPPROTO_IP {
        let bytes: [u8; 4] = value
            .get(..4)
            .filter(|_| value.len() >= 8)
            .and_then(|b| b.try_into().ok())
            .ok_or_else(|| errno(libc::EINVAL))?;
        IpAddr::V4(Ipv4Addr::from(bytes))
    } else {
        let bytes: [u8; 16] = value
            .get(..16)
            .filter(|_| value.len() >= 20)
            .and_then(|b| b.try_into().ok())
            .ok_or_else(|| errno(libc::EINVAL))?;
        IpAddr::V6(Ipv6Addr::from(bytes))
    };
    if !group.is_multicast() {
        return Err(errno(libc::EINVAL));
    }
    let join = matches!(
        (level, name),
        (libc::IPPROTO_IP, libc::IP_ADD_MEMBERSHIP)
            | (libc::IPPROTO_IPV6, libc::IPV6_ADD_MEMBERSHIP)
    );
    let groups = st.net.groups.entry(h).or_default();
    if join && groups.contains(&group) {
        return Err(errno(libc::EADDRINUSE));
    }
    // Linux's `net.ipv4.igmp_max_memberships`: IPv6 groups have no limit.
    if join && group.is_ipv4() && groups.iter().filter(|g| g.is_ipv4()).count() >= MAX_IPV4_GROUPS {
        return Err(errno(libc::ENOBUFS));
    }
    if join {
        groups.insert(group);
    }
    if !join && !groups.remove(&group) {
        return Err(errno(libc::EADDRNOTAVAIL));
    }
    if groups.is_empty() {
        st.net.groups.remove(&h);
    }
    Ok(())
}

/// Whether a socket of `host` is a member of `group`.
fn host_member(st: &State, host: Host, group: IpAddr) -> bool {
    st.net
        .groups
        .iter()
        .any(|(h, groups)| groups.contains(&group) && st.socket(*h).is_ok_and(|s| s.host == host))
}

/// The hosts with a member of `group`: those [`host_member`] holds for,
/// found in one pass over the members rather than one per host.
fn member_hosts(st: &State, group: IpAddr) -> BTreeSet<Host> {
    st.net
        .groups
        .iter()
        .filter(|(_, groups)| groups.contains(&group))
        .filter_map(|(h, _)| st.socket(*h).ok().map(|s| s.host))
        .collect()
}

/// Send `data` from datagram socket `h` to `dest`, a multicast group or a
/// broadcast address: a copy to each host it reaches, each through the
/// faults of its own link. Sending to a broadcast address needs
/// `SO_BROADCAST`, or fails with `EACCES`.
pub(super) fn send(
    st: &mut State,
    h: SimHandle,
    dest: SocketAddr,
    data: Vec<u8>,
    tos: u8,
) -> io::Result<usize> {
    let socket = st.socket(h)?;
    let src = socket.host;
    let hosts: Vec<Host> = if is_broadcast(dest.ip()) {
        if socket.int_option((libc::SOL_SOCKET, libc::SO_BROADCAST)) == 0 {
            return Err(errno(libc::EACCES));
        }
        let net = match dest.ip() {
            IpAddr::V4(v4) if !v4.is_broadcast() => v4.octets()[1],
            _ => subnet(st, src),
        };
        all_hosts(st)
            .into_iter()
            .filter(|host| subnet(st, *host) == net)
            .collect()
    } else {
        let (ttl, looped) = if dest.is_ipv4() {
            (
                socket.int_option((libc::IPPROTO_IP, libc::IP_MULTICAST_TTL)),
                socket.int_option((libc::IPPROTO_IP, libc::IP_MULTICAST_LOOP)),
            )
        } else {
            (
                socket.int_option((libc::IPPROTO_IPV6, libc::IPV6_MULTICAST_HOPS)),
                socket.int_option((libc::IPPROTO_IPV6, libc::IPV6_MULTICAST_LOOP)),
            )
        };
        let here = subnet(st, src);
        let members = member_hosts(st, dest.ip());
        all_hosts(st)
            .into_iter()
            .filter(|host| {
                let reached = if *host == src {
                    looped != 0
                } else {
                    ttl >= 2 || (ttl == 1 && subnet(st, *host) == here)
                };
                reached && members.contains(host)
            })
            .collect()
    };
    let socket = st.socket(h)?;
    let local = socket.local.clone();
    let after = match &socket.state {
        SocketState::Dgram(d) => d.last_arrival,
        _ => Duration::ZERO,
    };
    let own = source_ip(&st.net, src, local.as_ref(), &dest);
    let port = match local {
        Some(Addr::Inet(l)) => l.port(),
        _ => 0,
    };
    let mut last = after;
    for to_host in hosts {
        let inner = SocketAddr::new(own, port);
        // A rebound NAT sends what leaves the machine from its own address.
        let from = if to_host == src {
            inner
        } else {
            st.net.nat_out.get(&(src, inner)).copied().unwrap_or(inner)
        };
        let packet = Packet::Datagram {
            sender: h,
            from: Addr::Inet(from),
            to: Addr::Inet(dest),
            to_host,
            data: data.clone(),
            tos,
            target: None,
        };
        last = last.max(transmit_from(st, src, false, after, packet));
    }
    if let Ok(SocketState::Dgram(d)) = st.socket_mut(h).map(|s| &mut s.state) {
        d.last_arrival = last;
    }
    Ok(data.len())
}

/// Deliver a datagram that socket `sender` sent to `to`, a multicast group
/// or broadcast address, on `host`: to every datagram socket bound to its
/// port and to the wildcard or that address, as Linux does. A multicast
/// datagram goes only to the members of its group, and to the sockets on a
/// host with a member that take every group: with `IP_MULTICAST_ALL` for an
/// IPv4 group (on by default for an IPv4 socket, off for an IPv6 one), with
/// `IPV6_MULTICAST_ALL` (on by default) for an IPv6 group. A
/// connected socket takes only what its peer sends. There is no port
/// unreachable error.
pub(super) fn deliver(
    st: &mut State,
    host: Host,
    sender: SimHandle,
    from: &Addr,
    to: SocketAddr,
    data: &[u8],
    tos: u8,
) {
    let group = to.ip();
    let member_here = group.is_multicast() && host_member(st, host, group);
    let mut receivers = Vec::new();
    // Only the datagram sockets bound on `host` can take it: they are one
    // run of the map, from the least inet address, the least of all.
    let first = (Kind::Dgram, host, Addr::Inet(SocketAddr::from(([0; 4], 0))));
    let on_host = st
        .net
        .bound
        .range(first..)
        .take_while(|((kind, at, _), _)| *kind == Kind::Dgram && *at == host);
    for ((kind, at, addr), primary) in on_host {
        let Addr::Inet(a) = addr else { continue };
        let family = a.is_ipv4() == to.is_ipv4() || st.net.dual_stack.contains(primary);
        if *kind != Kind::Dgram
            || *at != host
            || a.port() != to.port()
            || !family
            || !(a.ip().is_unspecified() || a.ip() == group)
        {
            continue;
        }
        receivers.push(*primary);
        receivers.extend_from_slice(st.net.members(*primary));
    }
    let mut delivered = false;
    for h in receivers {
        let takes = |s: &Socket| {
            if !group.is_multicast() {
                return true;
            }
            let joined = st.net.groups.get(&h).is_some_and(|g| g.contains(&group));
            let all = if group.is_ipv4() {
                s.int_option((libc::IPPROTO_IP, libc::IP_MULTICAST_ALL)) != 0
            } else {
                s.int_option((libc::IPPROTO_IPV6, IPV6_MULTICAST_ALL)) != 0
            };
            joined || (all && member_here)
        };
        let Ok(socket) = st.socket(h) else { continue };
        if !takes(socket) || !takes_from(st, h, from) {
            continue;
        }
        if let Ok(Socket {
            state: SocketState::Dgram(d),
            ..
        }) = st.socket_mut(h)
        {
            d.inbox.push_back(Received {
                data: data.to_vec(),
                sender,
                from: from.clone(),
                to: Addr::Inet(to),
                tos,
            });
            d.readers.wake_all();
            delivered = true;
        }
    }
    if !delivered {
        log::dropped_on_arrival(st, Reason::NoReceiver);
    }
}

/// Whether `name` at `level` is a multicast TTL (hop limit) or loop option
/// that the switch options of `setsockopt` do not cover.
pub(super) fn is_multicast_option(level: i32, name: i32) -> bool {
    matches!(
        (level, name),
        (
            libc::IPPROTO_IP,
            libc::IP_MULTICAST_TTL | libc::IP_MULTICAST_ALL
        ) | (
            libc::IPPROTO_IPV6,
            libc::IPV6_MULTICAST_HOPS | libc::IPV6_MULTICAST_LOOP
        )
    )
}

/// The value Linux keeps for a multicast TTL (hop limit) or loop option: a
/// TTL of -1 is the default, 1, and one past 255 is `EINVAL`, as is an
/// IPv6 loop or an `IP_MULTICAST_ALL` other than 0 or 1.
pub(super) fn multicast_option(level: i32, name: i32, value: &[u8]) -> io::Result<i32> {
    let v = option_int(level, value)?;
    match (level, name) {
        (libc::IPPROTO_IP, libc::IP_MULTICAST_TTL)
        | (libc::IPPROTO_IPV6, libc::IPV6_MULTICAST_HOPS) => match v {
            -1 => Ok(1),
            0..=255 => Ok(v),
            _ => Err(errno(libc::EINVAL)),
        },
        (libc::IPPROTO_IPV6, _) if !(0..=1).contains(&v) => Err(errno(libc::EINVAL)),
        (libc::IPPROTO_IP, libc::IP_MULTICAST_ALL) if !(0..=1).contains(&v) => {
            Err(errno(libc::EINVAL))
        }
        _ => Ok(i32::from(v != 0)),
    }
}
