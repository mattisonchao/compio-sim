//! A socket's own state: its names and options.

use std::collections::BTreeMap;
use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::time::Duration;

use socket2::SockAddr;

use super::arrive::named_by;
use super::multicast::{IPV6_MULTICAST_ALL, is_multicast_option, multicast_option};
use super::options::{TCP_RCVBUF, TCP_SNDBUF, default_option};
use super::{Addr, Dgram, Kind, Socket, SocketState};
use crate::world::tcp_info::{self, TcpState};
use crate::world::{Host, errno};

/// The default send and receive buffer of every socket but TCP's: Linux's
/// `net.core.wmem_default` and `rmem_default`.
const CORE_BUFFER: i32 = 212_992;

impl Socket {
    pub(crate) fn new(host: Host, domain: i32, ty: i32, protocol: i32) -> io::Result<Self> {
        if ![libc::AF_INET, libc::AF_INET6, libc::AF_UNIX].contains(&domain) {
            return Err(errno(libc::EAFNOSUPPORT));
        }
        let kind = match ty & !(libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC) {
            libc::SOCK_STREAM => Kind::Stream,
            libc::SOCK_DGRAM => Kind::Dgram,
            _ => return Err(errno(libc::ESOCKTNOSUPPORT)),
        };
        // The protocols Linux has for each type; any other fails with
        // `EPROTONOSUPPORT`. 0 picks the type's own.
        let protocol = match (protocol, kind, domain) {
            (0, _, libc::AF_UNIX) => 0,
            (0 | libc::IPPROTO_TCP, Kind::Stream, _) => libc::IPPROTO_TCP,
            (0 | libc::IPPROTO_UDP, Kind::Dgram, _) => libc::IPPROTO_UDP,
            (p @ libc::IPPROTO_MPTCP, Kind::Stream, libc::AF_INET | libc::AF_INET6)
            | (p @ libc::IPPROTO_UDPLITE, Kind::Dgram, libc::AF_INET | libc::AF_INET6)
            | (p @ libc::IPPROTO_ICMP, Kind::Dgram, libc::AF_INET)
            | (p @ libc::IPPROTO_ICMPV6, Kind::Dgram, libc::AF_INET6) => p,
            _ => return Err(errno(libc::EPROTONOSUPPORT)),
        };
        Ok(Self {
            host,
            family: domain,
            kind,
            protocol,
            local: None,
            stale_name: None,
            port_listed: None,
            routed: false,
            addr_locked: false,
            idle_shut: (false, false),
            connect_attempt: 0,
            peer: None,
            options: BTreeMap::new(),
            state: match kind {
                Kind::Stream => SocketState::Idle,
                Kind::Dgram => SocketState::Dgram(Dgram::default()),
            },
        })
    }

    pub(super) fn is_unix(&self) -> bool {
        self.family == libc::AF_UNIX
    }

    /// Whether it is a datagram socket, UDP or Unix.
    pub(crate) fn is_datagram(&self) -> bool {
        self.kind == Kind::Dgram
    }

    /// The error of a read with `MSG_OOB`, as Linux gives it with no urgent
    /// data, which the simulated network never sends: `ENOTCONN` on a TCP
    /// listener, `EINVAL` on any other stream, `EOPNOTSUPP` on a Unix
    /// datagram socket. A UDP socket ignores the flag.
    pub(crate) fn oob_read_error(&self) -> Option<i32> {
        match (self.kind, &self.state) {
            (Kind::Dgram, _) if self.is_unix() => Some(libc::EOPNOTSUPP),
            (Kind::Dgram, _) => None,
            (_, SocketState::Listening { .. }) if !self.is_unix() => Some(libc::ENOTCONN),
            _ => Some(libc::EINVAL),
        }
    }

    fn unspecified(&self) -> Addr {
        match self.family {
            libc::AF_INET6 => Addr::Inet(SocketAddr::from((Ipv6Addr::UNSPECIFIED, 0))),
            libc::AF_UNIX => Addr::Unix(None),
            _ => Addr::Inet(SocketAddr::from((Ipv4Addr::UNSPECIFIED, 0))),
        }
    }

    /// `addr` as this socket names it; see [`named_by`].
    pub(super) fn name(&self, addr: &Addr) -> SockAddr {
        named_by(self.family, addr)
    }

    pub(crate) fn local_addr(&self) -> SockAddr {
        let local = self.local.clone().or_else(|| self.stale_name.clone());
        self.name(&local.unwrap_or_else(|| self.unspecified()))
    }

    /// The peer's address. As on Linux, an IP peer on port 0 (a datagram
    /// socket connected to port 0) counts as none.
    pub(crate) fn peer_addr(&self) -> io::Result<SockAddr> {
        match (&self.peer, &self.state) {
            (Some(Addr::Inet(a)), _) if a.port() == 0 => Err(errno(libc::ENOTCONN)),
            // A reset TCP connection is closed, and so is one closed both ways:
            // it has no peer any more. A Unix stream keeps its peer.
            (_, SocketState::Stream(s)) if (s.reset || s.closed_both_ways()) && !self.is_unix() => {
                Err(errno(libc::ENOTCONN))
            }
            (Some(peer), SocketState::Stream(_) | SocketState::Dgram(_)) => Ok(self.name(peer)),
            _ => Err(errno(libc::ENOTCONN)),
        }
    }

    /// Whether this socket may connect or send to `addr`, as Linux checks
    /// it: an IPv4 socket cannot reach an IPv6 address (`EAFNOSUPPORT`),
    /// and an IPv6-only socket has no route to an IPv4-mapped one
    /// (`ENETUNREACH`).
    pub(super) fn check_family(&self, addr: &SockAddr) -> io::Result<()> {
        let mapped = addr
            .as_socket_ipv6()
            .is_some_and(|a| a.ip().to_ipv4_mapped().is_some());
        // Bound to an IPv6 address of its own, an IPv6 socket has no IPv4 side.
        let v6_bound = !self.routed
            && matches!(&self.local, Some(Addr::Inet(SocketAddr::V6(a))) if !a.ip().is_unspecified());
        match self.family {
            libc::AF_INET if addr.is_ipv6() => Err(errno(libc::EAFNOSUPPORT)),
            libc::AF_INET6
                if (mapped || addr.is_ipv4())
                    && (v6_bound
                        || self.int_option((libc::IPPROTO_IPV6, libc::IPV6_V6ONLY)) != 0) =>
            {
                Err(errno(libc::ENETUNREACH))
            }
            _ => Ok(()),
        }
    }

    /// Whether this is an IPv6 socket that takes IPv4 traffic too: one with
    /// `IPV6_V6ONLY` off, as Linux leaves it by default.
    pub(super) fn dual_stack(&self) -> bool {
        self.family == libc::AF_INET6
            && self.int_option((libc::IPPROTO_IPV6, libc::IPV6_V6ONLY)) == 0
    }

    /// Reads the option `name` at `level` into `buf`, as much as fits, at
    /// time `now`, and returns its full length. Reading `SO_ERROR` clears
    /// the pending error.
    pub(crate) fn getsockopt(
        &mut self,
        level: i32,
        name: i32,
        buf: &mut [u8],
        now: Duration,
    ) -> io::Result<usize> {
        self.check_level(level, true)?;
        let int = |v: i32| v.to_ne_bytes().to_vec();
        let value = match (level, name) {
            (libc::IPPROTO_TCP, libc::TCP_INFO) => self.tcp_info(now)?,
            (libc::SOL_SOCKET, libc::SO_TYPE) => int(match self.kind {
                Kind::Stream => libc::SOCK_STREAM,
                Kind::Dgram => libc::SOCK_DGRAM,
            }),
            (libc::SOL_SOCKET, libc::SO_PROTOCOL) => int(self.protocol),
            (libc::SOL_SOCKET, libc::SO_DOMAIN) => int(self.family),
            (libc::SOL_SOCKET, libc::SO_ERROR) => int(self.take_error().unwrap_or(0)),
            (libc::SOL_SOCKET, libc::SO_ACCEPTCONN) => int(i32::from(matches!(
                self.state,
                SocketState::Listening { .. }
            ))),
            // compio-net reads a successful get as GSO support: one datagram
            // per send instead.
            (libc::SOL_UDP, libc::UDP_SEGMENT | libc::UDP_GRO) => {
                return Err(errno(libc::ENOPROTOOPT));
            }
            key => match self.options.get(&key) {
                Some(v) => v.clone(),
                None => self
                    .default_option(key)
                    .ok_or_else(|| errno(libc::ENOPROTOOPT))?,
            },
        };
        let n = value.len().min(buf.len());
        buf[..n].copy_from_slice(&value[..n]);
        Ok(n)
    }

    /// The error pending on the socket, which `SO_ERROR` reads and clears,
    /// as Linux's `sk_err`: a datagram socket's ICMP error, a failed
    /// connect, or a reset no call has reported yet. A failed connect leaves
    /// the socket free to connect again.
    fn take_error(&mut self) -> Option<i32> {
        let unix = self.is_unix();
        match &mut self.state {
            SocketState::Dgram(d) => d.error.take(),
            SocketState::Connecting { result, .. } => {
                let code = result.take()?.raw_os_error();
                self.state = SocketState::Idle;
                code
            }
            SocketState::Stream(s) if s.reset && !s.reset_reported => {
                s.reset_reported = true;
                Some(s.reset_error(unix))
            }
            _ => None,
        }
    }

    /// The `struct tcp_info` of a TCP socket at time `now`. Like Linux,
    /// other sockets fail with `EOPNOTSUPP`.
    fn tcp_info(&self, now: Duration) -> io::Result<Vec<u8>> {
        if self.kind != Kind::Stream || self.is_unix() {
            return Err(errno(libc::EOPNOTSUPP));
        }
        let (state, counters) = match &self.state {
            SocketState::Idle | SocketState::Dgram(_) => (TcpState::Close, None),
            SocketState::Listening { .. } => (TcpState::Listen, None),
            SocketState::Connecting { result: None, .. } => (TcpState::SynSent, None),
            SocketState::Connecting {
                result: Some(_), ..
            } => (TcpState::Close, None),
            SocketState::Stream(s) => (s.tcp_state(), Some(&s.counters)),
        };
        Ok(tcp_info::encode(state, counters, now))
    }

    /// Whether `SO_REUSEPORT` is set: the socket may share its address with
    /// others that set it too.
    pub(super) fn reuse_port(&self) -> bool {
        self.options
            .get(&(libc::SOL_SOCKET, libc::SO_REUSEPORT))
            .is_some_and(|v| v.iter().any(|b| *b != 0))
    }

    /// Whether `SO_REUSEADDR` is set: a TCP socket may bind over connections
    /// that hold its address, if they set it too.
    pub(super) fn reuse_addr(&self) -> bool {
        self.options
            .get(&(libc::SOL_SOCKET, libc::SO_REUSEADDR))
            .is_some_and(|v| v.iter().any(|b| *b != 0))
    }

    /// Whether `SO_LINGER` is on with a zero timeout: close aborts the
    /// connection with a RST.
    pub(super) fn lingers_zero(&self) -> bool {
        let int = |v: &[u8]| i32::from_ne_bytes(v.try_into().expect("four bytes"));
        self.options
            .get(&(libc::SOL_SOCKET, libc::SO_LINGER))
            .is_some_and(|v| v.len() >= 8 && int(&v[..4]) != 0 && int(&v[4..8]) == 0)
    }

    pub(crate) fn setsockopt(&mut self, level: i32, name: i32, value: &[u8]) -> io::Result<()> {
        self.check_level(level, false)?;
        if (level, name) == (libc::SOL_UDP, libc::UDP_GRO)
            || (level, name) == (libc::SOL_UDP, libc::UDP_SEGMENT)
        {
            return Err(errno(libc::ENOPROTOOPT));
        }
        let value = match (level, name) {
            (libc::SOL_SOCKET, libc::SO_SNDBUF | libc::SO_RCVBUF) => {
                buffer_size(name, value)?.to_ne_bytes().to_vec()
            }
            (libc::IPPROTO_TCP, libc::TCP_KEEPIDLE | libc::TCP_KEEPINTVL | libc::TCP_KEEPCNT) => {
                // The limits Linux enforces.
                let max = if name == libc::TCP_KEEPCNT {
                    127
                } else {
                    32767
                };
                match value
                    .get(..4)
                    .map(|v| i32::from_ne_bytes(v.try_into().expect("four bytes")))
                {
                    Some(v) if (1..=max).contains(&v) => v.to_ne_bytes().to_vec(),
                    _ => return Err(errno(libc::EINVAL)),
                }
            }
            // Linux fixes the families of a socket when it binds.
            (libc::IPPROTO_IPV6, libc::IPV6_V6ONLY) if self.local.is_some() => {
                return Err(errno(libc::EINVAL));
            }
            // `struct linger`: `l_onoff`, then `l_linger`. Linux keeps the
            // switch as 0 or 1, and takes the time only when it turns
            // lingering on.
            (libc::SOL_SOCKET, libc::SO_LINGER) => match value.get(..8) {
                Some(linger) => {
                    let on = int_of(&linger[..4]) != 0;
                    let time = if on {
                        int_of(&linger[4..])
                    } else {
                        self.options
                            .get(&(level, name))
                            .and_then(|old| old.get(4..8))
                            .map_or(0, int_of)
                    };
                    [i32::from(on).to_ne_bytes(), time.to_ne_bytes()].concat()
                }
                None => return Err(errno(libc::EINVAL)),
            },
            // Linux keeps a switch as 0 or 1.
            key if is_switch(key) => i32::from(option_int(level, value)? != 0)
                .to_ne_bytes()
                .to_vec(),
            // 1 to 255, or -1 for the default.
            (libc::IPPROTO_IP, libc::IP_TTL) => match option_int(level, value)? {
                -1 => {
                    self.options.remove(&(level, name));
                    return Ok(());
                }
                ttl @ 1..=255 => ttl.to_ne_bytes().to_vec(),
                _ => return Err(errno(libc::EINVAL)),
            },
            (libc::IPPROTO_IP | libc::IPPROTO_IPV6, _) if is_multicast_option(level, name) => {
                multicast_option(level, name, value)?.to_ne_bytes().to_vec()
            }
            _ => value.to_vec(),
        };
        self.options.insert((level, name), value);
        Ok(())
    }

    /// The size of the send (`SO_SNDBUF`) or receive (`SO_RCVBUF`) buffer.
    /// A stream send asks it of both ends, so it reads the size in place,
    /// as [`default_option`](Self::default_option) would give it, without
    /// copying the option's bytes.
    pub(super) fn buffer(&self, name: i32) -> usize {
        let key = (libc::SOL_SOCKET, name);
        let size = match self.options.get(&key) {
            Some(bytes) => <[u8; 4]>::try_from(bytes.as_slice())
                .ok()
                .map(i32::from_ne_bytes),
            None => self.default_buffer(name),
        };
        size.map_or(0, |v| v.max(0) as usize)
    }

    /// The default of buffer option `name`, as an int: the value
    /// [`default_option`](Self::default_option) gives in bytes.
    fn default_buffer(&self, name: i32) -> Option<i32> {
        let tcp = self.kind == Kind::Stream && !self.is_unix();
        match name {
            libc::SO_SNDBUF | libc::SO_RCVBUF if !tcp => Some(CORE_BUFFER),
            libc::SO_SNDBUF => Some(TCP_SNDBUF),
            libc::SO_RCVBUF => Some(TCP_RCVBUF),
            _ => self
                .default_option((libc::SOL_SOCKET, name))
                .and_then(|v| <[u8; 4]>::try_from(v.as_slice()).ok())
                .map(i32::from_ne_bytes),
        }
    }
}

/// The buffer size Linux keeps for a `SO_SNDBUF` or `SO_RCVBUF` request: the
/// request capped at the system maximum, doubled for bookkeeping overhead,
/// and no smaller than the minimum. `getsockopt` reports it. As Linux
/// (`min_t(u32, ..)`), the request is unsigned: -1 is a huge one.
fn buffer_size(name: i32, value: &[u8]) -> io::Result<i32> {
    // The defaults of `net.core.wmem_max`/`rmem_max` and the kernel's
    // minimums.
    const MAX: u32 = 212_992;
    let min = if name == libc::SO_SNDBUF { 4608 } else { 2304 };
    let requested = match value.len() {
        4.. => u32::from_ne_bytes(value[..4].try_into().expect("four bytes")),
        _ => return Err(errno(libc::EINVAL)),
    };
    let kept = i32::try_from(requested.min(MAX)).expect("the maximum fits");
    Ok((kept * 2).max(min))
}

/// Whether the option `key` is a switch, which Linux keeps as 0 or 1.
fn is_switch(key: (i32, i32)) -> bool {
    matches!(
        key,
        (
            libc::SOL_SOCKET,
            libc::SO_REUSEADDR | libc::SO_REUSEPORT | libc::SO_KEEPALIVE | libc::SO_BROADCAST
        ) | (libc::IPPROTO_TCP, libc::TCP_NODELAY)
            | (
                libc::IPPROTO_IP,
                libc::IP_PKTINFO | libc::IP_RECVTOS | libc::IP_MULTICAST_LOOP
            )
            | (
                libc::IPPROTO_IPV6,
                libc::IPV6_V6ONLY
                    | libc::IPV6_RECVPKTINFO
                    | libc::IPV6_RECVTCLASS
                    | IPV6_MULTICAST_ALL
            )
    )
}

/// The int value of an option set at `level`: Linux needs a whole int,
/// except at the IPv4 level, which takes a single byte too.
pub(super) fn option_int(level: i32, value: &[u8]) -> io::Result<i32> {
    match value.len() {
        4.. => Ok(int_of(&value[..4])),
        1.. if level == libc::IPPROTO_IP => Ok(i32::from(value[0])),
        _ => Err(errno(libc::EINVAL)),
    }
}

fn int_of(bytes: &[u8]) -> i32 {
    i32::from_ne_bytes(bytes.try_into().expect("four bytes"))
}

impl Socket {
    /// What Linux reports for an option of this socket that was never set:
    /// TCP has buffer sizes of its own, every other socket starts with
    /// `net.core.wmem_default` and `rmem_default`.
    pub(super) fn default_option(&self, key: (i32, i32)) -> Option<Vec<u8>> {
        let tcp = self.kind == Kind::Stream && !self.is_unix();
        match key {
            (libc::SOL_SOCKET, libc::SO_SNDBUF | libc::SO_RCVBUF) if !tcp => {
                Some(CORE_BUFFER.to_ne_bytes().to_vec())
            }
            // Linux turns it on for an IPv4 socket only.
            (libc::IPPROTO_IP, libc::IP_MULTICAST_ALL) => Some(
                i32::from(self.family == libc::AF_INET)
                    .to_ne_bytes()
                    .to_vec(),
            ),
            _ => default_option(key),
        }
    }
}

/// As on Linux, the unspecified address `named` means this host, over
/// loopback; a socket on an IPv4 address of its own (`v4_local`) takes `::`
/// as IPv4 loopback.
pub(super) fn this_host(named: Addr, v4_local: bool) -> Addr {
    match named {
        Addr::Inet(a) if a.ip().is_unspecified() => {
            let ip = match a {
                SocketAddr::V4(_) => IpAddr::V4(Ipv4Addr::LOCALHOST),
                SocketAddr::V6(_) if v4_local => IpAddr::V4(Ipv4Addr::LOCALHOST),
                SocketAddr::V6(_) => IpAddr::V6(Ipv6Addr::LOCALHOST),
            };
            Addr::Inet(SocketAddr::new(ip, a.port()))
        }
        named => named,
    }
}
