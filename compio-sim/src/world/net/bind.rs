//! Binding a socket to an address, chosen or picked by the system.

use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

use compio::driver::sim::SimHandle;
use socket2::SockAddr;

use super::multicast::is_many;
use super::table::overlaps;
use super::unix::{autobind_unix, name_peers};
use super::{Addr, Kind, Net, Socket, SocketState};
use crate::world::{Host, Object, State, errno};

/// Whether a connection holds the TCP address `addr` of `host` against
/// socket `h`: an open connection (accepted, or connected), or one in
/// TIME_WAIT. As in Linux, `SO_REUSEADDR` on both sockets lets `h` bind over
/// it, and so does `SO_REUSEPORT` on both. Listeners and other bound
/// sockets are [`Net::in_use`]'s.
fn held(st: &State, h: SimHandle, host: Host, addr: SocketAddr, dual: bool) -> io::Result<bool> {
    let socket = st.socket(h)?;
    let (reuse_addr, reuse_port) = (socket.reuse_addr(), socket.reuse_port());
    let shares = |holder_addr: bool, holder_port: bool| {
        (reuse_addr && holder_addr) || (reuse_port && holder_port)
    };
    let open = st.objects.iter().any(|(other, object)| {
        let Object::Socket(s) = object else {
            return false;
        };
        let (Some(Addr::Inet(local)), SocketState::Stream(stream)) = (&s.local, &s.state) else {
            return false;
        };
        // A reset or timed-out connection has let its port go.
        *other != h
            && s.host == host
            && s.kind == Kind::Stream
            && !stream.reset
            && !stream.timed_out
            && overlaps(addr, dual, *local, st.net.dual_stack.contains(other))
            && !shares(s.reuse_addr(), s.reuse_port())
    });
    Ok(open
        || st.net.time_wait_any(host, addr.port(), |t| {
            t.host == host
                && t.until > st.now
                && overlaps(addr, dual, t.addr, t.dual)
                && !shares(t.reuse_addr, t.reuse_port)
        }))
}

/// The source address peers see for a socket of `host` bound to `local` (or
/// not bound) sending to `dest`.
pub(super) fn source_ip(net: &Net, host: Host, local: Option<&Addr>, dest: &SocketAddr) -> IpAddr {
    match local {
        Some(Addr::Inet(a)) if !a.ip().is_unspecified() => a.ip(),
        _ => match (dest.ip().is_loopback(), dest.is_ipv4()) {
            (true, true) => IpAddr::V4(Ipv4Addr::LOCALHOST),
            (true, false) => IpAddr::V6(Ipv6Addr::LOCALHOST),
            (false, v4) => net.host_ip(host, v4),
        },
    }
}

pub(crate) fn bind(st: &mut State, h: SimHandle, addr: &SockAddr) -> io::Result<()> {
    let result = bind_to(st, h, addr);
    // Linux sets the address before it looks for the port, and resets it to
    // the wildcard when the port is taken: a name the socket kept (after a
    // failed connect) loses its address, not its port.
    if let Err(e) = &result
        && e.raw_os_error() == Some(libc::EADDRINUSE)
        && let Ok(socket) = st.socket_mut(h)
        && let Some(Addr::Inet(a)) = &mut socket.stale_name
    {
        a.set_ip(unspecified(a.ip()));
    }
    if result.is_ok() {
        name_peers(st, h);
    }
    result
}

fn bind_to(st: &mut State, h: SimHandle, addr: &SockAddr) -> io::Result<()> {
    let mapped = addr
        .as_socket_ipv6()
        .is_some_and(|a| a.ip().to_ipv4_mapped().is_some());
    let socket = st.socket(h)?;
    check_bind_family(socket.family, addr)?;
    let addr = Addr::from_sock(addr)?;
    if socket.local.is_some() {
        // As Linux's unix_autobind, naming only the family asks a Unix socket
        // for a name it has already.
        if socket.is_unix() && addr == Addr::Unix(None) {
            return Ok(());
        }
        return Err(errno(libc::EINVAL));
    }
    // An IPv6-only socket has no IPv4 side to bind an IPv4-mapped address
    // to.
    if mapped
        && socket.family == libc::AF_INET6
        && socket.int_option((libc::IPPROTO_IPV6, libc::IPV6_V6ONLY)) != 0
    {
        return Err(errno(libc::EINVAL));
    }
    let (kind, host) = (socket.kind, socket.host);
    let addr = match addr {
        Addr::Inet(mut a) => {
            // A machine binds only its own addresses; the root host is lenient.
            // A datagram socket may bind a multicast group or a broadcast
            // address, to take only what is sent to it.
            if host != Host::ROOT
                && st.net.route(host, &Addr::Inet(a)) != host
                && !(kind == Kind::Dgram && is_many(a.ip()))
            {
                return Err(errno(libc::EADDRNOTAVAIL));
            }
            let dual = a.ip().is_unspecified() && a.is_ipv6() && st.socket(h)?.dual_stack();
            st.net.expire_time_wait(st.now);
            if kind == Kind::Stream && a.port() != 0 && held(st, h, host, a, dual)? {
                return Err(errno(libc::EADDRINUSE));
            }
            if a.port() == 0 {
                a.set_port(st.net.ephemeral_port(kind, host, a.ip(), dual)?);
                st.net.picked_port.insert(h);
            } else if st.net.in_use(kind, host, &Addr::Inet(a), dual) {
                // With `SO_REUSEPORT` on both, the address is shared.
                let primary = st.net.bound.get(&(kind, host, Addr::Inet(a))).copied();
                match primary {
                    Some(p)
                        if st.socket(h)?.reuse_port()
                            && st.socket(p).is_ok_and(Socket::reuse_port) =>
                    {
                        st.net.reuse.entry(p).or_default().push(h);
                        // A program attached before the bind becomes the
                        // group's, as one attached after it would.
                        if let Some(program) = st.net.programs.remove(&h) {
                            st.net.programs.insert(p, program);
                        }
                        if dual {
                            st.net.dual_stack.insert(h);
                        }
                        st.socket_mut(h)?.local = Some(Addr::Inet(a));
                        return Ok(());
                    }
                    // A wildcard and a specific address on one port, all
                    // with `SO_REUSEPORT`: each keeps its own address, and
                    // traffic goes to the most specific.
                    None if st.socket(h)?.reuse_port()
                        && overlapping_reuse_port(st, kind, host, a, dual) => {}
                    _ => return Err(errno(libc::EADDRINUSE)),
                }
            }
            if dual {
                st.net.dual_stack.insert(h);
            }
            Addr::Inet(a)
        }
        Addr::Unix(Some(path)) => {
            // A Unix socket lives in the file system; an existing path, even
            // a stale socket file, is in use.
            let now = st.now;
            let ino = st.fs().make_socket_node(&path, now)?;
            st.net.unix_nodes.insert((host, ino), h);
            Addr::Unix(Some(path))
        }
        // Naming only the family asks for an abstract name, as Linux's
        // autobind gives.
        Addr::Unix(None) => autobind_unix(st, kind, host)?,
        // An abstract name lives in the machine's own namespace, not in
        // the file system.
        Addr::Abstract(name) => {
            let addr = Addr::Abstract(name);
            if st.net.in_use(kind, host, &addr, false) {
                return Err(errno(libc::EADDRINUSE));
            }
            addr
        }
    };
    st.net.bound.insert((kind, host, addr.clone()), h);
    let locked = matches!(&addr, Addr::Inet(a) if !a.ip().is_unspecified());
    let socket = st.socket_mut(h)?;
    socket.addr_locked |= locked;
    socket.local = Some(addr);
    Ok(())
}

pub(super) fn autobind(st: &mut State, h: SimHandle, dest: Option<&Addr>) -> io::Result<()> {
    let socket = st.socket(h)?;
    if socket.local.is_some() {
        return Ok(());
    }
    // A Unix socket that connects or sends stays unnamed and unbound, as on
    // Linux (without `SO_PASSCRED`): it may bind a name later.
    if socket.is_unix() {
        return Ok(());
    }
    let (kind, host) = (socket.kind, socket.host);
    // An address the program bound stays after its port was given back.
    let kept = match (&socket.stale_name, socket.addr_locked) {
        (Some(Addr::Inet(a)), true) => Some(a.ip()),
        _ => None,
    };
    let ip = match dest {
        _ if kept.is_some() => kept.expect("checked"),
        // A connected stream reports the address its peers see.
        Some(Addr::Inet(d)) if kind == Kind::Stream => source_ip(&st.net, host, None, d),
        _ => match socket.family {
            libc::AF_INET6 => IpAddr::V6(Ipv6Addr::UNSPECIFIED),
            _ => IpAddr::V4(Ipv4Addr::UNSPECIFIED),
        },
    };
    let dual = ip.is_unspecified() && ip.is_ipv6() && socket.dual_stack();
    st.net.expire_time_wait(st.now);
    let port = match dest {
        Some(Addr::Inet(d)) if kind == Kind::Stream => connect_port(st, host, ip, d)?,
        _ => st.net.ephemeral_port(kind, host, ip, dual)?,
    };
    st.net.picked_port.insert(h);
    if dual {
        st.net.dual_stack.insert(h);
    }
    let local = SocketAddr::new(ip, port);
    let addr = Addr::Inet(local);
    if matches!(dest, Some(Addr::Inet(_))) && kind == Kind::Stream {
        // Connections to other peers may hold the port too: the table
        // keeps the first.
        st.net.connect_bind(h, host, local);
        st.net.bound.insert_if_absent((kind, host, addr.clone()), h);
        st.socket_mut(h)?.routed = true;
    } else {
        st.net.bound.insert((kind, host, addr.clone()), h);
    }
    st.socket_mut(h)?.local = Some(addr);
    Ok(())
}

/// A datagram socket bound to a wildcard address and connected to `dest`
/// takes the source address of the route to it, keeping its port, as on
/// Linux: `getsockname` reports it, and only datagrams to it arrive. A
/// socket that shares its address through `SO_REUSEPORT`, or whose new
/// address is taken, keeps the wildcard.
pub(super) fn bind_to_route(st: &mut State, h: SimHandle, dest: &Addr) -> io::Result<()> {
    let socket = st.socket(h)?;
    let (Addr::Inet(d), Some(Addr::Inet(local))) = (dest, socket.local.clone()) else {
        return Ok(());
    };
    let (kind, host, family) = (socket.kind, socket.host, socket.family);
    let old = (kind, host, Addr::Inet(local));
    let same_family = match family {
        libc::AF_INET => d.is_ipv4(),
        _ => d.is_ipv6() || st.net.dual_stack.contains(&h),
    };
    if !local.ip().is_unspecified()
        || !same_family
        || st.net.bound.get(&old) != Some(&h)
        || st.net.reuse.contains_key(&h)
    {
        return Ok(());
    }
    let ip = source_ip(&st.net, host, None, d);
    let new = (kind, host, Addr::Inet(SocketAddr::new(ip, local.port())));
    if st.net.bound.contains_key(&new) {
        return Ok(());
    }
    st.net.bound.remove(&old);
    st.net.dual_stack.remove(&h);
    st.socket_mut(h)?.local = Some(new.2.clone());
    st.net.bound.insert(new, h);
    st.socket_mut(h)?.routed = true;
    Ok(())
}

/// The connect of stream `h` failed. As on Linux: a port the system picked
/// is given back (the socket is unbound, though `getsockname` still reports
/// it), and a port the program chose stays bound; an address the route
/// chose goes back to the unspecified one, and an address the program bound
/// stays.
pub(super) fn forget_route(st: &mut State, h: SimHandle) {
    let picked = st.net.picked_port.contains(&h);
    let Ok(socket) = st.socket(h) else {
        return;
    };
    let (kind, host, reset_ip) = (socket.kind, socket.host, !socket.addr_locked);
    let Some(Addr::Inet(old)) = socket.local.clone() else {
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

/// Whether a socket of `family` may bind `addr`, as Linux checks it: a
/// socket address of its own family and of at least its size, `EINVAL` for
/// one too short, and `EAFNOSUPPORT` for another IP family.
fn check_bind_family(family: i32, addr: &SockAddr) -> io::Result<()> {
    let (len, other) = (addr.len() as usize, i32::from(addr.family()) != family);
    let least = match family {
        libc::AF_INET => size_of::<libc::sockaddr_in>(),
        libc::AF_INET6 => size_of::<libc::sockaddr_in6>(),
        // A Unix socket names its family before its length.
        _ if other => return Err(errno(libc::EINVAL)),
        _ => return Ok(()),
    };
    if len < least {
        Err(errno(libc::EINVAL))
    } else if other {
        Err(errno(libc::EAFNOSUPPORT))
    } else {
        Ok(())
    }
}

/// Stream `h` reached the closed state without the program closing it: a
/// reset, or keep-alive gave up. As on Linux, a port the system picked is
/// given back (the socket is unbound), though `getsockname` still reports
/// the address.
pub(super) fn release_port(st: &mut State, h: SimHandle) {
    if !st.net.picked_port.contains(&h) {
        return;
    }
    let Ok(socket) = st.socket(h) else {
        return;
    };
    let (kind, host) = (socket.kind, socket.host);
    let Some(old) = socket.local.clone() else {
        return;
    };
    st.net.unbind(kind, host, &old, h);
    if let Ok(socket) = st.socket_mut(h) {
        socket.local = None;
        socket.stale_name = Some(old);
        socket.routed = false;
    }
}

/// Datagram socket `h` dissolves its association (a connect to `AF_UNSPEC`).
/// As on Linux, a port the system picked is given back (the socket reports
/// port 0 again), and an address a route chose goes back to the unspecified
/// one; a port or an address the program bound stays.
pub(super) fn dissolve(st: &mut State, h: SimHandle) {
    let picked = st.net.picked_port.contains(&h);
    let Ok(socket) = st.socket(h) else {
        return;
    };
    let (kind, host, locked, dual) = (
        socket.kind,
        socket.host,
        socket.addr_locked,
        socket.family == libc::AF_INET6 && socket.dual_stack(),
    );
    let family = socket.family;
    let Some(Addr::Inet(old)) = socket.local.clone() else {
        return;
    };
    if picked {
        st.net.unbind(kind, host, &Addr::Inet(old), h);
        // Port 0 again, on an address the program bound.
        let ip = if locked {
            old.ip()
        } else {
            unspecified(old.ip())
        };
        if let Ok(socket) = st.socket_mut(h) {
            socket.local = None;
            socket.stale_name = Some(Addr::Inet(SocketAddr::new(ip, 0)));
            socket.routed = false;
        }
        return;
    }
    if locked || old.ip().is_unspecified() {
        return;
    }
    let ip = if family == libc::AF_INET6 {
        IpAddr::V6(Ipv6Addr::UNSPECIFIED)
    } else {
        IpAddr::V4(Ipv4Addr::UNSPECIFIED)
    };
    let new = (kind, host, Addr::Inet(SocketAddr::new(ip, old.port())));
    if st.net.bound.contains_key(&new) {
        return;
    }
    st.net.unbind(kind, host, &Addr::Inet(old), h);
    st.net.bound.insert(new.clone(), h);
    if dual {
        st.net.dual_stack.insert(h);
    }
    if let Ok(socket) = st.socket_mut(h) {
        socket.local = Some(new.2);
        socket.routed = false;
    }
}

/// The unspecified address of `ip`'s family.
fn unspecified(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V4(_) => IpAddr::V4(Ipv4Addr::UNSPECIFIED),
        IpAddr::V6(_) => IpAddr::V6(Ipv6Addr::UNSPECIFIED),
    }
}

/// The port a connect of `host` from `ip` to `dest` picks. As on Linux, the
/// connection's four-tuple must be unique, not its address: a port that
/// other connects picked is free for a connect to another peer, even while
/// one of them waits in TIME_WAIT, but a port bound any other way is taken.
/// Out of ports, the connect fails with `EADDRNOTAVAIL`.
fn connect_port(st: &mut State, host: Host, ip: IpAddr, dest: &SocketAddr) -> io::Result<u16> {
    let peer = Addr::Inet(*dest);
    let ports = st.net.ephemeral_ports(host);
    let span = ports.end() - ports.start() + 1;
    for _ in 0..span {
        let next = st.net.next_port.entry(host).or_default();
        let port = ports.start() + *next % span;
        *next = next.wrapping_add(1);
        if !taken_for(st, host, SocketAddr::new(ip, port), &peer) {
            return Ok(port);
        }
    }
    Err(errno(libc::EADDRNOTAVAIL))
}

/// Whether a connect of `host` from `local` to `peer` may not take
/// `local`'s port.
fn taken_for(st: &State, host: Host, local: SocketAddr, peer: &Addr) -> bool {
    let net = &st.net;
    // Each walk runs only when a socket holds the port, or the address.
    let bound = net.bound.port_used(Kind::Stream, host, local.port())
        && net.bound.iter().any(|((kind, other_host, addr), other)| {
            let Addr::Inet(addr) = addr else { return false };
            *kind == Kind::Stream
                && *other_host == host
                && !net.connect_bound.contains_key(other)
                && overlaps(local, false, *addr, net.dual_stack.contains(other))
        });
    let connected = net.connect_addr_used(host, local)
        && net.connect_bound.iter().any(|(other, (other_host, addr))| {
            *other_host == host
                && *addr == local
                && st
                    .socket(*other)
                    .is_ok_and(|s| s.peer.as_ref() == Some(peer))
        });
    bound
        || connected
        || net.time_wait_any(host, local.port(), |t| {
            t.host == host
                && t.until > st.now
                && overlaps(local, false, t.addr, t.dual)
                && !(t.connect_bound && t.peer.as_ref() != Some(peer))
        })
}

/// Whether every socket of `kind` bound on `host` to an address that
/// overlaps `addr` (`dual` for a dual-stack `[::]`), and every socket that
/// shares its address, has `SO_REUSEPORT`, as Linux needs to bind `addr`
/// beside them.
fn overlapping_reuse_port(
    st: &State,
    kind: Kind,
    host: Host,
    addr: SocketAddr,
    dual: bool,
) -> bool {
    st.net
        .bound
        .iter()
        .filter(|((k, o, b), holder)| {
            let Addr::Inet(b) = b else { return false };
            *k == kind && *o == host && overlaps(addr, dual, *b, st.net.dual_stack.contains(holder))
        })
        .all(|(_, holder)| {
            st.net
                .group(*holder)
                .iter()
                .all(|m| st.socket(*m).is_ok_and(Socket::reuse_port))
        })
}
