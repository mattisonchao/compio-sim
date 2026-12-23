//! Routes: what Linux's routing says of a destination before a socket
//! connects or sends to it.

use std::io;
use std::net::{IpAddr, SocketAddr};

use super::{Addr, Kind, Socket};
use crate::world::errno;

/// The scope of `addr` if it is a link-local IPv6 address. No simulated
/// machine has one: as Linux, one without a scope is invalid, and with one
/// there is nothing to bind (`EADDRNOTAVAIL` on an interface a machine has,
/// 1 its loopback and 2 its network interface; `ENODEV` on another) and no
/// route to it (`ENETUNREACH`).
pub(super) fn link_local(addr: &Addr) -> Option<u32> {
    match addr {
        Addr::Inet(SocketAddr::V6(a)) if a.ip().is_unicast_link_local() => Some(a.scope_id()),
        _ => None,
    }
}

/// What Linux's routing says of `named` when `socket` connects or sends a
/// datagram to it: a TCP connection can't go to a broadcast or multicast
/// address (`ENETUNREACH`), and a datagram goes to the IPv4 broadcast
/// address only with `SO_BROADCAST` set (`EACCES`). A connected datagram
/// socket's sends were routed when it connected.
pub(super) fn check_route(socket: &Socket, named: &Addr) -> io::Result<()> {
    let Addr::Inet(a) = named else {
        return Ok(());
    };
    let (broadcast, multicast) = match a.ip() {
        IpAddr::V4(ip) => (ip.is_broadcast(), ip.is_multicast()),
        IpAddr::V6(ip) => (false, ip.is_multicast()),
    };
    let allowed = socket.int_option((libc::SOL_SOCKET, libc::SO_BROADCAST)) != 0;
    match socket.kind {
        Kind::Stream if broadcast || multicast => Err(errno(libc::ENETUNREACH)),
        Kind::Dgram if broadcast && !allowed => Err(errno(libc::EACCES)),
        _ => Ok(()),
    }
}
