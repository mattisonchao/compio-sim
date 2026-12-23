//! Unix sockets: the peer a datagram socket connects or sends to, as
//! Linux finds it, what leaving a peer drops, and peers named as they are
//! when asked.

use std::io;

use compio::driver::sim::SimHandle;

use super::{Addr, Kind, Socket, SocketState};
use crate::world::{Host, Object, State, errno};

/// The Unix socket that `dest` reaches on `host`, and its name. As Linux's
/// `unix_find_bsd`, a path finds the socket through its file, whatever
/// the socket bound it as: a file renamed, linked, or reached through a
/// symlink. Another live socket may have bound that name since, so the
/// socket is the one found, and the name only names it as a peer. The
/// path is looked up as any path, and fails with the lookup's error
/// (`ENOENT`, `ENOTDIR`, `EACCES`, ...); a file that is not a socket's,
/// or whose socket is closed, fails with `ECONNREFUSED`. Other names are
/// their own, with no socket found here.
pub(super) fn unix_target(
    st: &mut State,
    host: Host,
    dest: &Addr,
) -> io::Result<(Addr, Option<SimHandle>)> {
    let Addr::Unix(Some(path)) = dest else {
        return Ok((dest.clone(), None));
    };
    let (ino, socket) = st.fs().socket_node(path)?;
    let h = *st
        .net
        .unix_nodes
        .get(&(host, ino))
        .filter(|_| socket)
        .ok_or_else(|| errno(libc::ECONNREFUSED))?;
    let name = st.socket(h).ok().and_then(|s| s.local.clone());
    Ok((name.ok_or_else(|| errno(libc::ECONNREFUSED))?, Some(h)))
}

/// The Unix socket of `kind` that `dest` reaches on `host`, as Linux's
/// `unix_find_other` finds it when a datagram socket connects or sends:
/// a path as [`unix_target`] finds it (`dest` becomes its name), an
/// abstract name nobody bound of that type fails with `ECONNREFUSED`, and
/// a path to a socket of the other type with `EPROTOTYPE`.
pub(super) fn unix_peer(
    st: &mut State,
    host: Host,
    kind: Kind,
    dest: &mut Addr,
) -> io::Result<SimHandle> {
    let (name, target) = unix_target(st, host, dest)?;
    *dest = name;
    match target {
        Some(h) if st.socket(h)?.kind == kind => Ok(h),
        Some(_) => Err(errno(libc::EPROTOTYPE)),
        None => st
            .net
            .lookup(kind, host, dest)
            .ok_or_else(|| errno(libc::ECONNREFUSED)),
    }
}

/// The listener a SYN for `to` on `host` reaches: the Unix socket its path
/// led to (`target`) if it listens and takes connections, or else the
/// socket listening at `to`.
pub(super) fn listener_for(
    st: &State,
    host: Host,
    to: &Addr,
    target: Option<SimHandle>,
) -> Option<SimHandle> {
    if let Some(t) = target {
        let listening = st
            .socket(t)
            .is_ok_and(|s| matches!(s.state, SocketState::Listening { .. }) && !s.idle_shut.0);
        return listening.then_some(t);
    }
    st.net
        .listeners
        .get(&(host, to.clone()))
        .copied()
        .or_else(|| match to {
            Addr::Inet(_) => st.net.lookup(Kind::Stream, host, to),
            Addr::Unix(_) | Addr::Abstract(_) => None,
        })
}

/// The Unix datagram socket that `h` sends to: `dest`, given (`given`) or
/// the one it connected to, found as [`unix_dgram_peer`] finds it, before
/// it sends, as Linux does. A peer it connected to that is gone leaves it
/// unconnected, as on Linux, and a receiver shut down for reading takes
/// nothing (`EPIPE`).
pub(super) fn unix_receiver(
    st: &mut State,
    h: SimHandle,
    dest: &mut Addr,
    given: bool,
) -> io::Result<SimHandle> {
    let connected = match &st.socket(h)?.state {
        SocketState::Dgram(d) if !given => d.unix_peer,
        _ => None,
    };
    let receiver = match unix_dgram_peer(st, h, dest, connected) {
        Ok(receiver) => receiver,
        Err(e) => {
            if !given && e.raw_os_error() == Some(libc::ECONNREFUSED) {
                let socket = st.socket_mut(h)?;
                socket.peer = None;
                if let SocketState::Dgram(d) = &mut socket.state
                    && let Some(old) = d.unix_peer.take()
                {
                    leave_peer(st, h, old);
                }
            }
            return Err(e);
        }
    };
    if matches!(&st.socket(receiver)?.state, SocketState::Dgram(d) if d.read_shut) {
        return Err(errno(libc::EPIPE));
    }
    Ok(receiver)
}

/// The Unix datagram socket named `dest` that `h` connects or sends to,
/// found as [`unix_peer`] finds it (which `dest` becomes), or `connected`,
/// the one `h` connected to, which must still be open (`ECONNREFUSED`):
/// one the program closed has no name. As Linux's `unix_may_send`, one
/// that is connected to another socket takes nothing from `h`: `EPERM`.
pub(super) fn unix_dgram_peer(
    st: &mut State,
    h: SimHandle,
    dest: &mut Addr,
    connected: Option<SimHandle>,
) -> io::Result<SimHandle> {
    let host = st.socket(h)?.host;
    let receiver = match connected {
        // A peer the program closed gave its name back at once.
        Some(peer) if st.socket(peer).is_ok_and(|s| s.local.is_some()) => peer,
        Some(_) => return Err(errno(libc::ECONNREFUSED)),
        None => unix_peer(st, host, Kind::Dgram, dest)?,
    };
    let other = st.socket(receiver)?;
    if let (Some(_), SocketState::Dgram(d)) = (&other.peer, &other.state)
        && d.unix_peer != Some(h)
    {
        return Err(errno(libc::EPERM));
    }
    Ok(receiver)
}

/// Unix socket `h` was just bound. Linux names a Unix socket's peer as
/// the peer is when asked: a datagram it sent before it bound reads as from
/// its new name, and so does the other end of a connection it made (accept
/// and getpeername).
///
/// Unix packets arrive the moment they are sent (`transmit_from` delivers
/// them at once), so none is on its way when the socket binds: the names
/// to change are all in inboxes, accept queues and connected sockets.
pub(super) fn name_peers(st: &mut State, h: SimHandle) {
    if let Ok(socket) = st.socket(h)
        && socket.is_unix()
        && let Some(name) = socket.local.clone()
    {
        let ends: Vec<SimHandle> = st
            .objects
            .iter()
            .filter_map(|(conn, o)| match o {
                Object::Socket(Socket {
                    state: SocketState::Stream(s),
                    ..
                }) if s.peer == Some(h) => Some(*conn),
                _ => None,
            })
            .collect();
        for object in st.objects.values_mut() {
            let Object::Socket(socket) = object else {
                continue;
            };
            match &mut socket.state {
                SocketState::Dgram(d) => {
                    for r in d.inbox.iter_mut().filter(|r| r.sender == h) {
                        r.from = name.clone();
                    }
                }
                SocketState::Listening { queue, .. } => {
                    for (_, from) in queue.iter_mut().filter(|(c, _)| ends.contains(c)) {
                        *from = name.clone();
                    }
                }
                _ => {}
            }
        }
        for conn in ends {
            if let Ok(socket) = st.socket_mut(conn) {
                socket.peer = Some(name.clone());
            }
        }
    }
}

/// Unix datagram socket `h` left `old`, the socket it was connected to, for
/// another or for none. As Linux's `unix_dgram_disconnected`, what `h` had
/// received is dropped, and if anything was, `old`, when still connected
/// to `h`, gets `ECONNRESET` as its pending error.
pub(super) fn leave_peer(st: &mut State, h: SimHandle, old: SimHandle) {
    let Ok(Socket {
        state: SocketState::Dgram(d),
        ..
    }) = st.socket_mut(h)
    else {
        return;
    };
    if d.inbox.is_empty() {
        return;
    }
    d.inbox.clear();
    if let Ok(Socket {
        peer: Some(_),
        state: SocketState::Dgram(d),
        ..
    }) = st.socket_mut(old)
        && d.unix_peer == Some(h)
    {
        d.error = Some(libc::ECONNRESET);
        d.readers.wake_all();
    }
}

/// A free abstract name of five hex digits on `host`, the form Linux's
/// autobind gives a Unix socket, taken in order from a counter per machine
/// (no draw, so a replay takes the same names). `EADDRINUSE` when all
/// 2^20 are taken.
pub(super) fn autobind_unix(st: &mut State, kind: Kind, host: Host) -> io::Result<Addr> {
    const NAMES: u32 = 1 << 20;
    for _ in 0..NAMES {
        let next = st.net.next_unix_name.entry(host).or_default();
        let name = format!("{:05x}", *next % NAMES);
        *next = (*next + 1) % NAMES;
        let addr = Addr::Abstract(name.into_bytes());
        if !st.net.in_use(kind, host, &addr, false) {
            return Ok(addr);
        }
    }
    Err(errno(libc::EADDRINUSE))
}
