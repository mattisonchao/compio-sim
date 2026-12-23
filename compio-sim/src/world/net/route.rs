//! Routes: what Linux's routing says of a destination before a socket
//! connects or sends to it.

use std::io;
use std::net::{IpAddr, SocketAddr};

use compio::driver::sim::SimHandle;

use super::bind::unspecified;
use super::{Addr, Kind, Socket};
use crate::world::{State, errno};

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

/// Stream `h` is disconnected after a failed connect, as Linux's
/// tcp_disconnect does when `connect` returns the failure or a shutdown
/// aborts the attempt: a port the system picked is given back (the socket
/// is unbound, though `getsockname` still reports it), and a port the
/// program chose stays bound; an address the route chose goes back to the
/// unspecified one, and an address the program bound stays. A failure that
/// only arrives gives the port back ([`release_port`](super::bind::release_port)) and keeps the
/// address until then.
pub(super) fn forget_route(st: &mut State, h: SimHandle) {
    let picked = st.net.picked_port.contains(&h);
    let Ok(socket) = st.socket(h) else {
        return;
    };
    let (kind, host, reset_ip) = (socket.kind, socket.host, !socket.addr_locked);
    let Some(Addr::Inet(old)) = socket.local.clone() else {
        // The port went back when the failure arrived: only the name the
        // socket reports changes.
        if reset_ip
            && let Ok(socket) = st.socket_mut(h)
            && let Some(Addr::Inet(stale)) = &mut socket.stale_name
        {
            stale.set_ip(unspecified(stale.ip()));
        }
        return;
    };
    let ip = if reset_ip {
        unspecified(old.ip())
    } else {
        old.ip()
    };
    let name = Addr::Inet(SocketAddr::new(ip, old.port()));
    if picked {
        st.net.unbind(kind, host, &Addr::Inet(old), h);
        if let Ok(socket) = st.socket_mut(h) {
            socket.local = None;
            socket.stale_name = Some(name);
            socket.routed = false;
        }
        return;
    }
    let new = (kind, host, name);
    if !reset_ip || old.ip().is_unspecified() || st.net.bound.contains_key(&new) {
        return;
    }
    st.net.unbind(kind, host, &Addr::Inet(old), h);
    st.net.bound.insert(new.clone(), h);
    if let Ok(socket) = st.socket_mut(h) {
        socket.local = Some(new.2);
        socket.routed = false;
    }
}
