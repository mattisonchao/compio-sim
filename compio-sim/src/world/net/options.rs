//! Socket options that act on the network: BPF programs, `setsockopt` and
//! TCP keep-alive.

use std::io;
use std::time::Duration;

use compio::driver::sim::SimHandle;

use super::arrive::{arrive, stream_mut, wake_writer};
use super::bind::release_port;
use super::{Kind, Packet, Socket, SocketState, Stream};
use crate::world::fs::{GID, UID};
use crate::world::{Event, State, bpf, errno};

/// Attaches a classic BPF program to the `SO_REUSEPORT` group of socket `h`
/// (`SO_ATTACH_REUSEPORT_CBPF`), in place of any it had. It picks the
/// group's socket for each datagram, run on its payload, and for each
/// connection, run on the SYN's payload, which is empty: it returns the
/// socket's index in the group (in bind order, the last socket taking the
/// place of one that leaves; for TCP, among the listening sockets). An index
/// past the end falls back to the usual hash. On a socket not yet bound, the
/// program waits for the bind. `EINVAL` for a program Linux would refuse.
pub(crate) fn attach_program(
    st: &mut State,
    h: SimHandle,
    insns: Vec<bpf::Insn>,
) -> io::Result<()> {
    let program = bpf::Program::new(insns).map_err(|_| errno(libc::EINVAL))?;
    let owner = group_owner(st, h)?;
    st.net.programs.insert(owner, program);
    Ok(())
}

/// The socket that holds the program of `h`'s group: its bound socket, or
/// `h` itself before it binds.
fn group_owner(st: &State, h: SimHandle) -> io::Result<SimHandle> {
    let socket = st.socket(h)?;
    if socket.is_unix() {
        return Err(errno(libc::EINVAL));
    }
    Ok(match &socket.local {
        Some(local) => {
            let key = (socket.kind, socket.host, local.clone());
            st.net.primary_of(&key, h).unwrap_or(h)
        }
        None => h,
    })
}

/// Set an option of socket `h`. A keep-alive option takes effect at once.
/// `SO_DETACH_REUSEPORT_BPF` removes the group's program (`ENOENT` without
/// one). A program attaches only through libc's `setsockopt`, whose
/// argument holds a pointer; see [`attach_program`].
pub(crate) fn set_option(
    st: &mut State,
    h: SimHandle,
    level: i32,
    name: i32,
    value: &[u8],
) -> io::Result<()> {
    match (level, name) {
        (libc::SOL_SOCKET, libc::SO_DETACH_REUSEPORT_BPF) => {
            let owner = group_owner(st, h)?;
            return match st.net.programs.remove(&owner) {
                Some(_) => Ok(()),
                None => Err(errno(libc::ENOENT)),
            };
        }
        (libc::SOL_SOCKET, libc::SO_ATTACH_REUSEPORT_CBPF | libc::SO_ATTACH_REUSEPORT_EBPF) => {
            return Err(errno(libc::EINVAL));
        }
        _ => {}
    }
    refuse_on_tcp(st.socket(h)?, level, name)?;
    let value = without_ecn(st.socket(h)?, level, name, value);
    st.socket_mut(h)?.setsockopt(level, name, &value)?;
    if matches!(
        (level, name),
        (libc::SOL_SOCKET, libc::SO_KEEPALIVE)
            | (
                libc::IPPROTO_TCP,
                libc::TCP_KEEPIDLE | libc::TCP_KEEPINTVL | libc::TCP_KEEPCNT
            )
    ) {
        arm_keepalive(st, h);
    }
    Ok(())
}

/// The multicast options a TCP socket refuses, as Linux does: the IPv4
/// multicast TTL and interface with `EINVAL`, the IPv6 hop limit and
/// interface with `ENOPROTOOPT`. A level the socket lacks fails first.
fn refuse_on_tcp(socket: &Socket, level: i32, name: i32) -> io::Result<()> {
    socket.check_level(level, false)?;
    if socket.kind != Kind::Stream || socket.is_unix() {
        return Ok(());
    }
    match (level, name) {
        (libc::IPPROTO_IP, libc::IP_MULTICAST_TTL | libc::IP_MULTICAST_IF) => {
            Err(errno(libc::EINVAL))
        }
        (libc::IPPROTO_IPV6, libc::IPV6_MULTICAST_HOPS | libc::IPV6_MULTICAST_IF) => {
            Err(errno(libc::ENOPROTOOPT))
        }
        _ => Ok(()),
    }
}

/// The value a TCP socket keeps of an `IP_TOS` or `IPV6_TCLASS` of `value`:
/// as on Linux, without the two ECN bits, which TCP itself sets. Any other
/// option, or a value Linux would refuse or take as the default, is kept as
/// given.
fn without_ecn(socket: &Socket, level: i32, name: i32, value: &[u8]) -> Vec<u8> {
    let tos = matches!(
        (level, name),
        (libc::IPPROTO_IP, libc::IP_TOS) | (libc::IPPROTO_IPV6, libc::IPV6_TCLASS)
    );
    if !tos || socket.kind != Kind::Stream || socket.is_unix() {
        return value.to_vec();
    }
    let v = match value.len() {
        4.. => i32::from_ne_bytes(value[..4].try_into().expect("four bytes")),
        1.. if level == libc::IPPROTO_IP => i32::from(value[0]),
        _ => return value.to_vec(),
    };
    if !(0..=0xff).contains(&v) {
        return value.to_vec();
    }
    (v & !0b11).to_ne_bytes().to_vec()
}

impl Socket {
    /// Whether this socket has the option level `level` (for a get with
    /// `get`), as on Linux: a Unix socket has only `SOL_SOCKET` and fails
    /// the others with `EOPNOTSUPP`; an IPv4 socket has no IPv6 level, a TCP
    /// socket no UDP level and a UDP socket no TCP level, whose options
    /// fail with `ENOPROTOOPT`, or with `EOPNOTSUPP` to get them on an IPv4
    /// socket.
    pub(super) fn check_level(&self, level: i32, get: bool) -> io::Result<()> {
        if level == libc::SOL_SOCKET {
            return Ok(());
        }
        if self.is_unix() {
            return Err(errno(libc::EOPNOTSUPP));
        }
        let has = match level {
            libc::IPPROTO_IPV6 => self.family == libc::AF_INET6,
            libc::IPPROTO_TCP => self.kind == Kind::Stream,
            libc::SOL_UDP => self.kind == Kind::Dgram,
            _ => true,
        };
        match has {
            true => Ok(()),
            false if get && self.family == libc::AF_INET => Err(errno(libc::EOPNOTSUPP)),
            false => Err(errno(libc::ENOPROTOOPT)),
        }
    }

    pub(super) fn int_option(&self, key: (i32, i32)) -> i32 {
        self.options
            .get(&key)
            .cloned()
            .or_else(|| self.default_option(key))
            .and_then(|v| {
                v.get(..4)
                    .map(|v| i32::from_ne_bytes(v.try_into().expect("four bytes")))
            })
            .unwrap_or(0)
    }

    /// The idle time, probe interval and probe count of keep-alive, if it is
    /// on.
    fn keepalive(&self) -> Option<(Duration, Duration, u32)> {
        if self.is_unix() || self.int_option((libc::SOL_SOCKET, libc::SO_KEEPALIVE)) == 0 {
            return None;
        }
        let secs = |name| Duration::from_secs(self.int_option((libc::IPPROTO_TCP, name)) as u64);
        Some((
            secs(libc::TCP_KEEPIDLE),
            secs(libc::TCP_KEEPINTVL),
            self.int_option((libc::IPPROTO_TCP, libc::TCP_KEEPCNT)) as u32,
        ))
    }

    /// The keep-alive settings of a connection that may still probe its peer:
    /// connected, not reset, and not closed both ways. As Linux's
    /// `tcp_keepalive_timer`, it probes in CLOSE_WAIT too, after the peer's FIN.
    fn probing(&self) -> Option<(Duration, Duration, u32)> {
        match &self.state {
            SocketState::Stream(s) if s.peer.is_some() && !s.reset && !s.closed_both_ways() => {
                self.keepalive()
            }
            _ => None,
        }
    }
}

/// (Re)schedule the keep-alive of socket `h`: its next probe is due once the
/// peer has been silent for the idle time, or one interval after an
/// unanswered probe. Without keep-alive, nothing is scheduled.
pub(super) fn arm_keepalive(st: &mut State, h: SimHandle) {
    clear_keepalive(st, h);
    let Ok(socket) = st.socket(h) else { return };
    let Some((idle, interval, _)) = socket.probing() else {
        return;
    };
    let SocketState::Stream(s) = &socket.state else {
        return;
    };
    let at = if s.probes == 0 {
        s.last_heard + idle
    } else {
        st.now + interval
    };
    let key = st.schedule(at, Event::KeepAlive(h));
    st.net.keepalives.insert(h, key);
}

pub(super) fn clear_keepalive(st: &mut State, h: SimHandle) {
    if let Some(key) = st.net.keepalives.remove(&h) {
        st.events.remove(&key);
    }
}

/// The peer of `h` was heard from: keep-alive starts counting again.
pub(super) fn heard(st: &mut State, h: SimHandle) {
    let now = st.now;
    if let Some(s) = stream_mut(st, h) {
        s.last_heard = now;
        s.probes = 0;
    }
}

/// What became of a keep-alive probe.
enum Probe {
    /// The peer acknowledged it.
    Answered,
    /// The peer's machine has no such connection and reset it.
    Reset,
    /// It went unanswered: the link is cut or the peer's machine is off.
    Lost,
}

/// Send a keep-alive probe from `h` to its peer. Probes carry no data, so a
/// lost one is not retransmitted: the next probe follows an interval later.
fn probe(st: &State, h: SimHandle) -> Probe {
    let Ok(socket) = st.socket(h) else {
        return Probe::Lost;
    };
    let SocketState::Stream(Stream {
        peer: Some(peer), ..
    }) = &socket.state
    else {
        return Probe::Lost;
    };
    let src = socket.host;
    let dst = match (st.socket(*peer), &socket.peer) {
        (Ok(p), _) => p.host,
        (Err(_), Some(addr)) => st.net.route(src, addr),
        (Err(_), None) => src,
    };
    let faults = &st.net.faults;
    if src != dst
        && (faults.blocked.contains(&(src, dst))
            || faults.blocked.contains(&(dst, src))
            || st.net.down.contains(&dst))
    {
        return Probe::Lost;
    }
    match st.socket(*peer) {
        Ok(Socket {
            state: SocketState::Stream(Stream {
                peer: Some(back), ..
            }),
            ..
        }) if *back == h => Probe::Answered,
        _ => Probe::Reset,
    }
}

/// The keep-alive event of socket `h` is due: probe the peer if it has been
/// silent long enough, and give up on it after the configured number of
/// unanswered probes, failing the connection with `ETIMEDOUT`.
pub(crate) fn keepalive_due(st: &mut State, h: SimHandle) {
    st.net.keepalives.remove(&h);
    let Some((idle, _, count)) = st.socket(h).ok().and_then(Socket::probing) else {
        return;
    };
    let now = st.now;
    let Some(s) = stream_mut(st, h) else { return };
    if s.probes == 0 && now < s.last_heard + idle {
        // Heard from the peer since this was scheduled.
        arm_keepalive(st, h);
        return;
    }
    if s.probes >= count {
        s.reset = true;
        s.timed_out = true;
        s.peer_closed = true;
        s.readers.wake_all();
        wake_writer(s);
        release_port(st, h);
        return;
    }
    match probe(st, h) {
        Probe::Answered => heard(st, h),
        Probe::Reset => {
            let to_host = st.socket(h).map_or(st.host, |s| s.host);
            arrive(st, Packet::Rst { to: h, to_host });
            return;
        }
        Probe::Lost => {
            if let Some(s) = stream_mut(st, h) {
                s.probes += 1;
            }
        }
    }
    arm_keepalive(st, h);
}

/// What Linux reports for an option that was never set, the same for every
/// socket; see [`Socket::default_option`].
pub(super) fn default_option(key: (i32, i32)) -> Option<Vec<u8>> {
    let int = |v: i32| Some(v.to_ne_bytes().to_vec());
    match key {
        (libc::SOL_SOCKET, libc::SO_LINGER) => Some(vec![0; 8]),
        (libc::SOL_SOCKET, libc::SO_SNDBUF) => int(16384),
        (libc::SOL_SOCKET, libc::SO_RCVBUF) => int(131072),
        (libc::SOL_SOCKET, libc::SO_BINDTODEVICE) => Some(Vec::new()),
        // Linux's `net.ipv4.tcp_keepalive_time`, `_intvl` and `_probes`.
        (libc::IPPROTO_TCP, libc::TCP_KEEPIDLE) => int(7200),
        (libc::IPPROTO_TCP, libc::TCP_KEEPINTVL) => int(75),
        (libc::IPPROTO_TCP, libc::TCP_KEEPCNT) => int(9),
        (libc::IPPROTO_IP, libc::IP_TTL) => int(64),
        (libc::IPPROTO_IP, libc::IP_MULTICAST_TTL) => int(1),
        (libc::IPPROTO_IP, libc::IP_MULTICAST_LOOP) => int(1),
        (libc::IPPROTO_IPV6, libc::IPV6_MULTICAST_LOOP) => int(1),
        // A zero `struct timeval`: no timeout.
        (libc::SOL_SOCKET, libc::SO_RCVTIMEO | libc::SO_SNDTIMEO) => {
            Some(vec![0; size_of::<libc::timeval>()])
        }
        (libc::SOL_SOCKET, libc::SO_RCVLOWAT | libc::SO_SNDLOWAT) => int(1),
        // Linux reports quick ACKs on until a connection turns interactive.
        (libc::IPPROTO_TCP, libc::TCP_QUICKACK) => int(1),
        (libc::IPPROTO_IPV6, libc::IPV6_UNICAST_HOPS) => int(64),
        (libc::IPPROTO_IPV6, libc::IPV6_MULTICAST_HOPS) => int(1),
        (
            libc::SOL_SOCKET,
            libc::SO_REUSEADDR | libc::SO_REUSEPORT | libc::SO_KEEPALIVE | libc::SO_BROADCAST,
        )
        | (libc::IPPROTO_TCP, libc::TCP_NODELAY)
        | (libc::SOL_SOCKET, libc::SO_OOBINLINE | libc::SO_PRIORITY)
        | (libc::IPPROTO_TCP, libc::TCP_USER_TIMEOUT | libc::TCP_CORK)
        | (
            libc::IPPROTO_IP,
            libc::IP_TOS
            | libc::IP_RECVERR
            | libc::IP_MULTICAST_IF
            | libc::IP_PKTINFO
            | libc::IP_RECVTOS,
        )
        | (
            libc::IPPROTO_IPV6,
            libc::IPV6_TCLASS
            | libc::IPV6_V6ONLY
            | libc::IPV6_MULTICAST_IF
            | libc::IPV6_RECVPKTINFO
            | libc::IPV6_RECVTCLASS,
        )
        | (libc::SOL_UDP, libc::UDP_CORK) => int(0),
        _ => None,
    }
}

/// Whether Linux keeps option `key` as a switch, 0 or 1, whatever value it
/// is given.
pub(super) fn is_switch(key: (i32, i32)) -> bool {
    matches!(
        key,
        (
            libc::SOL_SOCKET,
            libc::SO_REUSEADDR
                | libc::SO_REUSEPORT
                | libc::SO_KEEPALIVE
                | libc::SO_BROADCAST
                | libc::SO_OOBINLINE
        ) | (libc::IPPROTO_TCP, libc::TCP_NODELAY | libc::TCP_QUICKACK)
            | (
                libc::IPPROTO_IP,
                libc::IP_PKTINFO | libc::IP_RECVTOS | libc::IP_MULTICAST_LOOP
            )
            | (
                libc::IPPROTO_IPV6,
                libc::IPV6_V6ONLY | libc::IPV6_RECVPKTINFO | libc::IPV6_RECVTCLASS
            )
    )
}

/// The error Linux gives `setsockopt` of an option it refuses whatever the
/// value: one that can only be read (`ENOPROTOOPT`), a UDP offload the
/// simulation does not have, or `SO_REUSEPORT` turned on for a socket that
/// is not IP (`EOPNOTSUPP`).
pub(super) fn refused(unix: bool, level: i32, name: i32, value: &[u8]) -> Option<i32> {
    match (level, name) {
        (libc::SOL_UDP, libc::UDP_GRO | libc::UDP_SEGMENT)
        | (
            libc::SOL_SOCKET,
            libc::SO_ACCEPTCONN
            | libc::SO_TYPE
            | libc::SO_DOMAIN
            | libc::SO_PROTOCOL
            | libc::SO_ERROR
            | libc::SO_PEERCRED,
        ) => Some(libc::ENOPROTOOPT),
        (libc::IPPROTO_TCP, libc::TCP_INFO) if !unix => Some(libc::ENOPROTOOPT),
        (libc::SOL_SOCKET, libc::SO_REUSEPORT)
            if unix && value.get(..4).is_some_and(|v| v.iter().any(|b| *b != 0)) =>
        {
            Some(libc::EOPNOTSUPP)
        }
        _ => None,
    }
}

/// The value Linux keeps for an option set to `value`, for options it
/// adjusts: `SO_RCVLOWAT` 0 is 1, and a negative one is the largest, which
/// TCP caps at half its largest receive buffer (`tcp_rmem[2]`, 6 MiB by
/// default). A timeout (`SO_RCVTIMEO`, `SO_SNDTIMEO`) is checked as
/// [`timeout`] does. A negative `TCP_USER_TIMEOUT` fails with `EINVAL`, and a
/// `SO_PRIORITY` outside 0 to 6 with `EPERM`, as for a process without
/// `CAP_NET_ADMIN`. Others are kept as given.
pub(super) fn normalized(tcp: bool, level: i32, name: i32, value: &[u8]) -> io::Result<Vec<u8>> {
    if level == libc::SOL_SOCKET && matches!(name, libc::SO_RCVTIMEO | libc::SO_SNDTIMEO) {
        return timeout(value);
    }
    let int = |v: &[u8]| i32::from_ne_bytes(v.try_into().expect("four bytes"));
    Ok(match ((level, name), value.get(..4)) {
        ((libc::IPPROTO_TCP, libc::TCP_USER_TIMEOUT), Some(v)) if int(v) < 0 => {
            return Err(errno(libc::EINVAL));
        }
        ((libc::SOL_SOCKET, libc::SO_PRIORITY), Some(v)) if !(0..=6).contains(&int(v)) => {
            return Err(errno(libc::EPERM));
        }
        ((libc::SOL_SOCKET, libc::SO_RCVLOWAT), Some(v)) => {
            let v = int(v);
            let v = if v < 0 { i32::MAX } else { v };
            let v = if tcp { v.min(6 * 1024 * 1024 / 2) } else { v };
            v.max(1).to_ne_bytes().to_vec()
        }
        _ => value.to_vec(),
    })
}

/// A `struct timeval` timeout as Linux's `sock_set_timeout` takes it: a
/// shorter value fails with `EINVAL`, microseconds out of `0..1_000_000`
/// with `EDOM`, and a negative time is no timeout (zero). Linux then keeps
/// it in jiffies, which rounds it up to its tick (1 to 10 ms, as the kernel
/// is built); the simulation keeps it as given.
fn timeout(value: &[u8]) -> io::Result<Vec<u8>> {
    let size = size_of::<libc::timeval>();
    let Some(tv) = value.get(..size) else {
        return Err(errno(libc::EINVAL));
    };
    let field = |at: usize| i64::from_ne_bytes(tv[at..at + 8].try_into().expect("eight bytes"));
    if !(0..1_000_000).contains(&field(8)) {
        return Err(errno(libc::EDOM));
    }
    Ok(if field(0) < 0 {
        vec![0; size]
    } else {
        tv.to_vec()
    })
}

/// `SO_PEERCRED`'s `struct ucred` for `socket`, as Linux gives it: a Unix
/// stream socket that listens or is (or was) connected names the process
/// that made its peer, here the test process, whose pid every simulated
/// process shares, running as the simulated user; any other socket names
/// nobody (pid 0, ids -1).
pub(super) fn peer_cred(socket: &Socket) -> Vec<u8> {
    let named = socket.is_unix()
        && matches!(
            socket.state,
            SocketState::Listening { .. } | SocketState::Stream(_)
        );
    let (pid, uid, gid) = if named {
        (std::process::id(), UID, GID)
    } else {
        (0, u32::MAX, u32::MAX)
    };
    [pid.to_ne_bytes(), uid.to_ne_bytes(), gid.to_ne_bytes()].concat()
}
