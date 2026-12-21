//! The simulated network: TCP and Unix streams, UDP datagrams and a name
//! registry.
//!
//! Every machine has its own addresses, ports, loopback and Unix paths; the
//! code outside any process is one more host. A connection is a pair of
//! sockets that pass packets with a random one-way delay. A
//! stream keeps its bytes in order; datagrams may overtake each other.
//!
//! Faults act on links, one direction each, as packets are sent: partitions
//! (which hold stream packets and drop datagrams), clogs, extra latency,
//! connection resets, and datagram loss, duplication and reordering.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::io::{self, IoSlice};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, Shutdown, SocketAddr};
use std::path::PathBuf;
use std::task::{Poll, Waker};
use std::time::Duration;

use compio::driver::op::{RecvFlags, ReturnFlags};
use compio::driver::sim::{OpCx, OpId, RecvMeta, SimHandle};
use socket2::SockAddr;

use super::tcp_info::{self, Counters, TcpState};
use super::{Event, Host, Object, State, bpf, cmsg, errno};
use crate::Stream as RandomStream;

const EPHEMERAL_PORTS: std::ops::RangeInclusive<u16> = 32768..=60999;

/// The address of an IPv4 or IPv6 socket of the root host (the code outside
/// any process) that is not bound to one, as seen by its peers.
const HOST_V4: Ipv4Addr = Ipv4Addr::new(10, 0, 0, 1);
const HOST_V6: Ipv6Addr = Ipv6Addr::new(0xfd00, 0, 0, 0, 0, 0, 0, 1);

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Addr {
    Inet(SocketAddr),
    /// A Unix socket path; `None` is an unnamed socket.
    Unix(Option<PathBuf>),
}

impl Addr {
    /// The address `addr` names. The world keeps an IPv4-mapped IPv6 address
    /// (`::ffff:a.b.c.d`) as the IPv4 address it maps, so that an IPv6 socket
    /// reaches IPv4 sockets with it.
    fn from_sock(addr: &SockAddr) -> io::Result<Self> {
        if let Some(a) = addr.as_socket() {
            Ok(Self::Inet(unmapped(a)))
        } else if addr.is_unix() {
            Ok(Self::Unix(addr.as_pathname().map(PathBuf::from)))
        } else {
            Err(errno(libc::EAFNOSUPPORT))
        }
    }

    fn to_sock(&self) -> SockAddr {
        match self {
            Self::Inet(a) => SockAddr::from(*a),
            Self::Unix(Some(p)) => SockAddr::unix(p).expect("valid unix path"),
            Self::Unix(None) => unnamed_unix(),
        }
    }
}

/// `addr`, with an IPv4-mapped IPv6 address turned into the IPv4 address it
/// maps.
fn unmapped(addr: SocketAddr) -> SocketAddr {
    match addr {
        SocketAddr::V6(a) => match a.ip().to_ipv4_mapped() {
            Some(ip) => SocketAddr::new(IpAddr::V4(ip), a.port()),
            None => addr,
        },
        SocketAddr::V4(_) => addr,
    }
}

fn unnamed_unix() -> SockAddr {
    // An unnamed Unix address is just the family field.
    // SAFETY: an all-zero storage with the family set and the length of the
    // family field is a valid unnamed `sockaddr_un`.
    #[allow(unsafe_code)]
    unsafe {
        let mut storage = socket2::SockAddrStorage::zeroed();
        storage.view_as::<libc::sockaddr_un>().sun_family = libc::AF_UNIX as libc::sa_family_t;
        SockAddr::new(
            storage,
            std::mem::size_of::<libc::sa_family_t>() as libc::socklen_t,
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Kind {
    Stream,
    Dgram,
}

/// A socket object of the world.
pub(crate) struct Socket {
    family: i32,
    // The machine whose network stack the socket belongs to.
    pub(crate) host: Host,
    kind: Kind,
    protocol: i32,
    local: Option<Addr>,
    peer: Option<Addr>,
    options: BTreeMap<(i32, i32), Vec<u8>>,
    state: SocketState,
}

enum SocketState {
    Idle,
    Listening {
        queue: VecDeque<(SimHandle, Addr)>,
        waker: Option<Waker>,
        // The accept op waiting on the queue, if any, so that its cancel can
        // find it.
        accept: Option<OpId>,
    },
    Connecting {
        op: OpId,
        waker: Waker,
        result: Option<io::Error>,
    },
    Stream(Stream),
    Dgram(Dgram),
}

#[derive(Default)]
struct Stream {
    peer: Option<SimHandle>,
    inbox: VecDeque<u8>,
    reader: Option<Waker>,
    // The peer sent FIN: reads return 0 once the inbox is empty.
    eof: bool,
    // The peer closed its socket (not just its write half).
    peer_closed: bool,
    // A RST arrived: the next read fails, writes fail.
    reset: bool,
    reset_reported: bool,
    read_shut: bool,
    write_shut: bool,
    // This side sent its FIN before the peer's arrived: it closes first,
    // and goes to TIME_WAIT.
    fin_first: bool,
    // Bytes sent that the peer has not read yet: on their way or in its
    // inbox. They fill this socket's send buffer and the peer's receive
    // buffer; a write waits while both are full.
    unread: usize,
    writer: Option<Waker>,
    // When the last packet towards the peer arrives, so that bytes stay in
    // order.
    last_arrival: Duration,
    // The handshake finished and the connect op has not seen it yet.
    connect_pending: bool,
    // When the peer was last heard from: a packet of it arrived, or it took
    // one of ours. Keep-alive counts idle time from here.
    last_heard: Duration,
    // Keep-alive probes sent since then that went unanswered.
    probes: u32,
    // Keep-alive gave up on the peer: the next read fails with `ETIMEDOUT`.
    timed_out: bool,
    // What `TCP_INFO` reports.
    counters: Counters,
}

impl Stream {
    /// The connection's state as `TCP_INFO` reports it. The simulated
    /// network acknowledges a FIN at once, so the states that wait for that
    /// ACK are skipped.
    fn tcp_state(&self) -> TcpState {
        if self.reset || self.timed_out {
            return TcpState::Close;
        }
        match (self.write_shut, self.eof) {
            (false, false) => TcpState::Established,
            (false, true) => TcpState::CloseWait,
            (true, false) => TcpState::FinWait2,
            (true, true) if self.fin_first => TcpState::TimeWait,
            (true, true) => TcpState::Close,
        }
    }
}

/// A datagram waiting to be read.
#[derive(Clone)]
struct Received {
    data: Vec<u8>,
    from: Addr,
    to: Addr,
    // The traffic class (TOS) byte the sender set, which carries ECN.
    tos: u8,
}

#[derive(Default)]
struct Dgram {
    inbox: VecDeque<Received>,
    reader: Option<Waker>,
    error: Option<i32>,
    last_arrival: Duration,
}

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
        let protocol = match (protocol, kind, domain) {
            (0, _, libc::AF_UNIX) => 0,
            (0, Kind::Stream, _) => libc::IPPROTO_TCP,
            (0, Kind::Dgram, _) => libc::IPPROTO_UDP,
            (p, ..) => p,
        };
        Ok(Self {
            host,
            family: domain,
            kind,
            protocol,
            local: None,
            peer: None,
            options: BTreeMap::new(),
            state: match kind {
                Kind::Stream => SocketState::Idle,
                Kind::Dgram => SocketState::Dgram(Dgram::default()),
            },
        })
    }

    fn is_unix(&self) -> bool {
        self.family == libc::AF_UNIX
    }

    fn unspecified(&self) -> Addr {
        match self.family {
            libc::AF_INET6 => Addr::Inet(SocketAddr::from((Ipv6Addr::UNSPECIFIED, 0))),
            libc::AF_UNIX => Addr::Unix(None),
            _ => Addr::Inet(SocketAddr::from((Ipv4Addr::UNSPECIFIED, 0))),
        }
    }

    /// `addr` as this socket names it; see [`named_by`].
    fn name(&self, addr: &Addr) -> SockAddr {
        named_by(self.family, addr)
    }

    pub(crate) fn local_addr(&self) -> SockAddr {
        self.name(&self.local.clone().unwrap_or_else(|| self.unspecified()))
    }

    pub(crate) fn peer_addr(&self) -> io::Result<SockAddr> {
        match (&self.peer, &self.state) {
            (Some(peer), SocketState::Stream(_) | SocketState::Dgram(_)) => Ok(self.name(peer)),
            _ => Err(errno(libc::ENOTCONN)),
        }
    }

    /// Whether this is an IPv6 socket that takes IPv4 traffic too: one with
    /// `IPV6_V6ONLY` off, as Linux leaves it by default.
    fn dual_stack(&self) -> bool {
        self.family == libc::AF_INET6
            && self.int_option((libc::IPPROTO_IPV6, libc::IPV6_V6ONLY)) == 0
    }

    /// Reads the option `name` at `level` into `buf`, as much as fits, at
    /// time `now`, and returns its full length.
    pub(crate) fn getsockopt(
        &self,
        level: i32,
        name: i32,
        buf: &mut [u8],
        now: Duration,
    ) -> io::Result<usize> {
        let int = |v: i32| v.to_ne_bytes().to_vec();
        let value = match (level, name) {
            (libc::IPPROTO_TCP, libc::TCP_INFO) => self.tcp_info(now)?,
            (libc::SOL_SOCKET, libc::SO_TYPE) => int(match self.kind {
                Kind::Stream => libc::SOCK_STREAM,
                Kind::Dgram => libc::SOCK_DGRAM,
            }),
            (libc::SOL_SOCKET, libc::SO_PROTOCOL) => int(self.protocol),
            (libc::SOL_SOCKET, libc::SO_DOMAIN) => int(self.family),
            (libc::SOL_SOCKET, libc::SO_ERROR) => match &self.state {
                SocketState::Dgram(d) => int(d.error.unwrap_or(0)),
                _ => int(0),
            },
            // compio-net reads a successful get as GSO support: one datagram
            // per send instead.
            (libc::SOL_UDP, libc::UDP_SEGMENT | libc::UDP_GRO) => {
                return Err(errno(libc::ENOPROTOOPT));
            }
            key => match self.options.get(&key) {
                Some(v) => v.clone(),
                None => default_option(key).ok_or_else(|| errno(libc::ENOPROTOOPT))?,
            },
        };
        let n = value.len().min(buf.len());
        buf[..n].copy_from_slice(&value[..n]);
        Ok(n)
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
    fn reuse_port(&self) -> bool {
        self.options
            .get(&(libc::SOL_SOCKET, libc::SO_REUSEPORT))
            .is_some_and(|v| v.iter().any(|b| *b != 0))
    }

    /// Whether `SO_REUSEADDR` is set: a TCP socket may bind over connections
    /// that hold its address, if they set it too.
    fn reuse_addr(&self) -> bool {
        self.options
            .get(&(libc::SOL_SOCKET, libc::SO_REUSEADDR))
            .is_some_and(|v| v.iter().any(|b| *b != 0))
    }

    /// Whether `SO_LINGER` is on with a zero timeout: close aborts the
    /// connection with a RST.
    fn lingers_zero(&self) -> bool {
        let int = |v: &[u8]| i32::from_ne_bytes(v.try_into().expect("four bytes"));
        self.options
            .get(&(libc::SOL_SOCKET, libc::SO_LINGER))
            .is_some_and(|v| v.len() >= 8 && int(&v[..4]) != 0 && int(&v[4..8]) == 0)
    }

    pub(crate) fn setsockopt(&mut self, level: i32, name: i32, value: &[u8]) -> io::Result<()> {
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
            // `struct linger`: `l_onoff`, then `l_linger`.
            (libc::SOL_SOCKET, libc::SO_LINGER) => match value.get(..8) {
                Some(linger) => linger.to_vec(),
                None => return Err(errno(libc::EINVAL)),
            },
            _ => value.to_vec(),
        };
        self.options.insert((level, name), value);
        Ok(())
    }

    /// The size of the send (`SO_SNDBUF`) or receive (`SO_RCVBUF`) buffer.
    fn buffer(&self, name: i32) -> usize {
        let key = (libc::SOL_SOCKET, name);
        self.options
            .get(&key)
            .cloned()
            .or_else(|| default_option(key))
            .and_then(|v| v.try_into().ok())
            .map_or(0, |v| i32::from_ne_bytes(v).max(0) as usize)
    }
}

/// The buffer size Linux keeps for a `SO_SNDBUF` or `SO_RCVBUF` request: the
/// request capped at the system maximum, doubled for bookkeeping overhead,
/// and no smaller than the minimum. `getsockopt` reports it.
fn buffer_size(name: i32, value: &[u8]) -> io::Result<i32> {
    // The defaults of `net.core.wmem_max`/`rmem_max` and the kernel's
    // minimums.
    const MAX: i32 = 212_992;
    let min = if name == libc::SO_SNDBUF { 4608 } else { 2304 };
    let requested = match value.len() {
        4.. => i32::from_ne_bytes(value[..4].try_into().expect("four bytes")),
        _ => return Err(errno(libc::EINVAL)),
    };
    Ok((requested.clamp(0, MAX) * 2).max(min))
}

/// What Linux reports for an option that was never set.
fn default_option(key: (i32, i32)) -> Option<Vec<u8>> {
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
        (
            libc::SOL_SOCKET,
            libc::SO_REUSEADDR | libc::SO_REUSEPORT | libc::SO_KEEPALIVE | libc::SO_BROADCAST,
        )
        | (libc::IPPROTO_TCP, libc::TCP_NODELAY | libc::TCP_QUICKACK)
        | (libc::IPPROTO_IP, libc::IP_TOS)
        | (libc::IPPROTO_IPV6, libc::IPV6_TCLASS | libc::IPV6_V6ONLY) => int(0),
        _ => None,
    }
}

impl Socket {
    /// The traffic class (TOS) byte of a datagram sent with `control`: an
    /// `IP_TOS` or `IPV6_TCLASS` control message, else the socket option.
    fn send_tos(&self, control: &[u8]) -> u8 {
        let tos_key = match self.family {
            libc::AF_INET6 => (libc::IPPROTO_IPV6, libc::IPV6_TCLASS),
            _ => (libc::IPPROTO_IP, libc::IP_TOS),
        };
        let from_cmsg = cmsg::parse(control)
            .into_iter()
            .find_map(|(level, ty, data)| {
                matches!(
                    (level, ty),
                    (libc::IPPROTO_IP, libc::IP_TOS) | (libc::IPPROTO_IPV6, libc::IPV6_TCLASS)
                )
                .then(|| int_or_byte(data))
                .flatten()
            });
        from_cmsg
            .or_else(|| self.options.get(&tos_key).and_then(|v| int_or_byte(v)))
            .unwrap_or(0)
    }
}

/// The low byte of an `int` or a single byte, as Linux accepts TOS values.
fn int_or_byte(data: &[u8]) -> Option<u8> {
    match data.len() {
        1 => Some(data[0]),
        4 => Some(i32::from_ne_bytes(data.try_into().expect("4 bytes")) as u8),
        _ => None,
    }
}

/// Writes the control messages Linux delivers with `received` on a socket
/// with `options`: the destination (`IP_PKTINFO`, `IPV6_RECVPKTINFO`) and
/// the traffic class (`IP_RECVTOS`, `IPV6_RECVTCLASS`). Returns the bytes
/// written and whether some did not fit.
fn recv_control(
    options: &BTreeMap<(i32, i32), Vec<u8>>,
    received: &Received,
    control: &mut [u8],
) -> (usize, bool) {
    let Addr::Inet(to) = &received.to else {
        return (0, false);
    };
    let enabled = |level, name| {
        options
            .get(&(level, name))
            .is_some_and(|v| v.iter().any(|&b| b != 0))
    };
    // Loopback is interface 1; everything else arrives on one other interface.
    let ifindex: i32 = if to.ip().is_loopback() { 1 } else { 2 };
    let mut pktinfo = Vec::new();
    let mut tclass = Vec::new();
    let mut messages: Vec<(i32, i32, &[u8])> = Vec::new();
    match to.ip() {
        IpAddr::V4(ip) => {
            if enabled(libc::IPPROTO_IP, libc::IP_PKTINFO) {
                // struct in_pktinfo: interface, local address, header destination.
                pktinfo.extend_from_slice(&ifindex.to_ne_bytes());
                pktinfo.extend_from_slice(&ip.octets());
                pktinfo.extend_from_slice(&ip.octets());
                messages.push((libc::IPPROTO_IP, libc::IP_PKTINFO, &pktinfo));
            }
            if enabled(libc::IPPROTO_IP, libc::IP_RECVTOS) {
                messages.push((
                    libc::IPPROTO_IP,
                    libc::IP_TOS,
                    std::slice::from_ref(&received.tos),
                ));
            }
        }
        IpAddr::V6(ip) => {
            if enabled(libc::IPPROTO_IPV6, libc::IPV6_RECVPKTINFO) {
                // struct in6_pktinfo: address, interface.
                pktinfo.extend_from_slice(&ip.octets());
                pktinfo.extend_from_slice(&(ifindex as u32).to_ne_bytes());
                messages.push((libc::IPPROTO_IPV6, libc::IPV6_PKTINFO, &pktinfo));
            }
            if enabled(libc::IPPROTO_IPV6, libc::IPV6_RECVTCLASS) {
                tclass.extend_from_slice(&i32::from(received.tos).to_ne_bytes());
                messages.push((libc::IPPROTO_IPV6, libc::IPV6_TCLASS, &tclass));
            }
        }
    }
    cmsg::write(control, &messages)
}

/// Bound addresses and the name registry.
#[derive(Default)]
pub(crate) struct Net {
    // (kind, host, address) -> socket, for every bound socket. Each machine
    // has its own ports, loopback and Unix paths.
    bound: BTreeMap<(Kind, Host, Addr), SimHandle>,
    listeners: BTreeMap<(Host, Addr), SimHandle>,
    next_port: BTreeMap<Host, u16>,
    // The other sockets that share the address of a bound socket through
    // `SO_REUSEPORT`. With the bound socket first, they are the group in
    // Linux's order: by bind, and the last takes the place of one that leaves.
    reuse: BTreeMap<SimHandle, Vec<SimHandle>>,
    // The classic BPF program of each `SO_REUSEPORT` group, under its bound
    // socket, and of each socket not yet bound that has one.
    programs: BTreeMap<SimHandle, bpf::Program>,
    // NAT rebinding: the address each UDP flow source (a host and the
    // address its socket sends from) leaves its machine with, and back.
    nat_out: BTreeMap<(Host, SocketAddr), SocketAddr>,
    nat_in: BTreeMap<SocketAddr, (Host, SocketAddr)>,
    // Outer addresses that were rebound away: datagrams to them are lost.
    nat_gone: BTreeSet<SocketAddr>,
    // The number of NAT addresses handed out so far.
    nat_addresses: u32,
    // The IPv6 sockets bound to `[::]` that take IPv4 traffic too.
    dual_stack: BTreeSet<SimHandle>,
    // The bound sockets whose port the system picked: clients, which a NAT
    // rebinding moves.
    picked_port: BTreeSet<SimHandle>,
    // The addresses of every machine, and the machine of every address.
    addrs: BTreeMap<Host, (Ipv4Addr, Ipv6Addr)>,
    machines: BTreeMap<IpAddr, Host>,
    hosts: BTreeMap<String, Vec<IpAddr>>,
    // The queued timeout event of each socket whose connect waits for its
    // handshake.
    connect_timeouts: BTreeMap<SimHandle, (Duration, u64)>,
    // The queued keep-alive event of each socket that has one.
    keepalives: BTreeMap<SimHandle, (Duration, u64)>,
    // TCP connections closed by the side that closed first, which hold
    // their address until they leave TIME_WAIT.
    time_wait: Vec<TimeWait>,
    // The machines that are powered off: they answer nothing.
    pub(crate) down: BTreeSet<Host>,
    // A running hash of every datagram sent on the network, in order.
    datagram_digest: u64,
    pub(crate) faults: Faults,
}

impl Net {
    /// Gives `host` its addresses: packets to them reach its sockets, and its
    /// sockets send from them.
    pub(crate) fn add_machine(&mut self, host: Host, v4: Ipv4Addr, v6: Ipv6Addr) {
        self.addrs.insert(host, (v4, v6));
        self.machines.insert(IpAddr::V4(v4), host);
        self.machines.insert(IpAddr::V6(v6), host);
    }

    /// Every machine host.
    pub(crate) fn machine_hosts(&self) -> impl Iterator<Item = Host> + '_ {
        self.addrs.keys().copied()
    }

    /// The address `host` sends from to other machines.
    fn host_ip(&self, host: Host, v4: bool) -> IpAddr {
        match (self.addrs.get(&host), v4) {
            (Some((ip, _)), true) => IpAddr::V4(*ip),
            (Some((_, ip)), false) => IpAddr::V6(*ip),
            (None, true) => IpAddr::V4(HOST_V4),
            (None, false) => IpAddr::V6(HOST_V6),
        }
    }

    /// The host that receives what `from` sends to `addr`: `from` itself for
    /// loopback and Unix addresses, the machine with that address, or the
    /// root host for any other address.
    fn route(&self, from: Host, addr: &Addr) -> Host {
        match addr {
            Addr::Inet(a) if !a.ip().is_loopback() && !a.ip().is_unspecified() => {
                self.machines.get(&a.ip()).copied().unwrap_or(Host::ROOT)
            }
            _ => from,
        }
    }

    /// A hash of the payload of every UDP datagram sent so far, in order,
    /// lost ones included.
    pub(crate) fn datagram_digest(&self) -> u64 {
        self.datagram_digest
    }

    fn digest_datagram(&mut self, data: &[u8]) {
        // FNV-1a over the bytes, then the length, so that a split payload
        // hashes differently.
        let mut h = self.datagram_digest ^ 0xcbf2_9ce4_8422_2325;
        for &b in data {
            h = (h ^ u64::from(b)).wrapping_mul(0x0000_0100_0000_01b3);
        }
        h = (h ^ data.len() as u64).wrapping_mul(0x0000_0100_0000_01b3);
        self.datagram_digest = h;
    }

    pub(crate) fn add_host(&mut self, name: &str, ip: IpAddr) {
        self.hosts
            .entry(name.to_ascii_lowercase())
            .or_default()
            .push(ip);
    }

    pub(crate) fn remove_host(&mut self, name: &str) {
        self.hosts.remove(&name.to_ascii_lowercase());
    }

    pub(crate) fn resolve(&self, host: &str, port: u16) -> io::Result<Vec<SocketAddr>> {
        let host = host.to_ascii_lowercase();
        if host == "localhost" && !self.hosts.contains_key(&host) {
            return Ok(vec![SocketAddr::from((Ipv4Addr::LOCALHOST, port))]);
        }
        match self.hosts.get(&host) {
            Some(ips) => Ok(ips.iter().map(|ip| SocketAddr::new(*ip, port)).collect()),
            None => Err(io::Error::other(format!(
                "failed to lookup address information: {host}: Name or service not known"
            ))),
        }
    }

    fn ephemeral_port(
        &mut self,
        kind: Kind,
        host: Host,
        ip: IpAddr,
        dual: bool,
    ) -> io::Result<u16> {
        let span = EPHEMERAL_PORTS.end() - EPHEMERAL_PORTS.start() + 1;
        for _ in 0..span {
            let next = self.next_port.entry(host).or_default();
            let port = EPHEMERAL_PORTS.start() + *next % span;
            *next = next.wrapping_add(1);
            let addr = SocketAddr::new(ip, port);
            if !self.in_use(kind, host, &Addr::Inet(addr), dual)
                && !(kind == Kind::Stream && self.in_time_wait(host, addr, dual))
            {
                return Ok(port);
            }
        }
        Err(errno(libc::EADDRINUSE))
    }

    /// Whether `addr` clashes with a bound address: the same, or a wildcard
    /// and a specific address on the same port. A dual-stack `[::]` (`dual`,
    /// for `addr`) clashes with every IPv4 address on its port too.
    fn in_use(&self, kind: Kind, host: Host, addr: &Addr, dual: bool) -> bool {
        match addr {
            Addr::Inet(a) => self.bound.iter().any(|((k, o, b), h)| {
                let Addr::Inet(b) = b else { return false };
                *k == kind && *o == host && overlaps(*a, dual, *b, self.dual_stack.contains(h))
            }),
            Addr::Unix(_) => self.bound.contains_key(&(kind, host, addr.clone())),
        }
    }

    /// Whether a TCP connection of `host` in TIME_WAIT holds an address that
    /// clashes with `addr`.
    fn in_time_wait(&self, host: Host, addr: SocketAddr, dual: bool) -> bool {
        self.time_wait
            .iter()
            .any(|t| t.host == host && overlaps(addr, dual, t.addr, t.dual))
    }

    /// Drops the TIME_WAIT entries that ended by `now`.
    fn expire_time_wait(&mut self, now: Duration) {
        self.time_wait.retain(|t| t.until > now);
    }

    /// The host of `conn`, a socket closed first whose connection still
    /// holds its address, so that the peer's packets to it cross the same
    /// links as before.
    fn closing_host(&self, conn: SimHandle) -> Option<Host> {
        self.time_wait
            .iter()
            .find(|t| t.conn == conn)
            .map(|t| t.host)
    }

    /// `host` lost power: its connections in TIME_WAIT are gone.
    pub(crate) fn forget_time_wait(&mut self, host: Host) {
        self.time_wait.retain(|t| t.host != host);
    }

    /// The socket of `kind` bound to receive at `addr`.
    fn lookup(&self, kind: Kind, host: Host, addr: &Addr) -> Option<SimHandle> {
        if let Some(h) = self.bound.get(&(kind, host, addr.clone())) {
            return Some(*h);
        }
        let Addr::Inet(a) = addr else { return None };
        let any = if a.is_ipv4() {
            IpAddr::V4(Ipv4Addr::UNSPECIFIED)
        } else {
            IpAddr::V6(Ipv6Addr::UNSPECIFIED)
        };
        let v6_any = Addr::Inet(SocketAddr::new(IpAddr::V6(Ipv6Addr::UNSPECIFIED), a.port()));
        self.bound
            .get(&(kind, host, Addr::Inet(SocketAddr::new(any, a.port()))))
            .copied()
            // A dual-stack `[::]` takes IPv4 traffic its port has no IPv4
            // socket for.
            .or_else(|| {
                self.bound
                    .get(&(kind, host, v6_any))
                    .copied()
                    .filter(|h| a.is_ipv4() && self.dual_stack.contains(h))
            })
    }

    fn unbind(&mut self, kind: Kind, host: Host, addr: &Addr, h: SimHandle) {
        self.dual_stack.remove(&h);
        self.picked_port.remove(&h);
        let key = (kind, host, addr.clone());
        let listener = (host, addr.clone());
        if let Some(primary) = self.primary_of(&key, h) {
            let mut group = self.group(primary);
            self.reuse.remove(&primary);
            let program = self.programs.remove(&primary);
            // As in Linux, the group's last socket takes the leaving one's
            // place, so the program's indexes of the others stay.
            let at = group.iter().position(|m| *m == h).expect("in its group");
            group.swap_remove(at);
            match group.first().copied() {
                Some(next) => {
                    self.bound.insert(key, next);
                    if group.len() > 1 {
                        self.reuse.insert(next, group[1..].to_vec());
                    }
                    if let Some(program) = program {
                        self.programs.insert(next, program);
                    }
                    if self.listeners.get(&listener) == Some(&h) {
                        self.listeners.insert(listener.clone(), next);
                    }
                }
                None => {
                    self.bound.remove(&key);
                }
            }
        }
        if self.listeners.get(&listener) == Some(&h) {
            self.listeners.remove(&listener);
        }
    }

    /// The bound socket of the group `h` belongs to at `key`: `h` itself, or
    /// the socket whose address it shares.
    fn primary_of(&self, key: &(Kind, Host, Addr), h: SimHandle) -> Option<SimHandle> {
        let primary = *self.bound.get(key)?;
        (primary == h || self.reuse.get(&primary).is_some_and(|m| m.contains(&h)))
            .then_some(primary)
    }

    /// The socket a datagram or connection for the group of `primary` goes
    /// to, by its program run on `packet`: `None` without a program or when
    /// it returns an index past the end of `candidates`.
    fn steer(
        &self,
        primary: SimHandle,
        candidates: &[SimHandle],
        packet: &[u8],
    ) -> Option<SimHandle> {
        let index = self.programs.get(&primary)?.run(packet);
        candidates.get(usize::try_from(index).ok()?).copied()
    }

    /// Whether `h` shares the address of another socket.
    fn is_member(&self, h: SimHandle) -> bool {
        self.reuse.values().any(|members| members.contains(&h))
    }

    /// `primary` and the sockets that share its address.
    fn group(&self, primary: SimHandle) -> Vec<SimHandle> {
        let mut group = vec![primary];
        group.extend(self.reuse.get(&primary).into_iter().flatten().copied());
        group
    }
}

/// Whether addresses `a` and `b` clash on one host: the same port, and the
/// same address or a wildcard and a specific address of its family. A
/// dual-stack `[::]` (`a_dual`, `b_dual`) clashes with every IPv4 address on
/// its port too.
fn overlaps(a: SocketAddr, a_dual: bool, b: SocketAddr, b_dual: bool) -> bool {
    let clash = if b.is_ipv4() == a.is_ipv4() {
        b.ip() == a.ip() || b.ip().is_unspecified() || a.ip().is_unspecified()
    } else if a.is_ipv4() {
        b_dual
    } else {
        a_dual
    };
    b.port() == a.port() && clash
}

/// A TCP connection closed by the side that closed first. It holds its
/// address in FIN_WAIT until the peer's FIN arrives, at most
/// [`FIN_WAIT_TIMEOUT`], and then in TIME_WAIT for the configured time.
struct TimeWait {
    // The closed socket, which the peer's packets are still addressed to.
    conn: SimHandle,
    host: Host,
    addr: SocketAddr,
    // The socket was a dual-stack `[::]`.
    dual: bool,
    reuse_addr: bool,
    reuse_port: bool,
    // The peer's FIN arrived: the connection is in TIME_WAIT proper.
    fin_received: bool,
    until: Duration,
}

/// How long a connection closed first waits for the peer's FIN before it
/// lets its address go: Linux's `tcp_fin_timeout` default for an orphaned
/// FIN_WAIT_2.
const FIN_WAIT_TIMEOUT: Duration = Duration::from_secs(60);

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
        || st.net.time_wait.iter().any(|t| {
            t.host == host
                && t.until > st.now
                && overlaps(addr, dual, t.addr, t.dual)
                && !shares(t.reuse_addr, t.reuse_port)
        }))
}

/// The source address peers see for a socket of `host` bound to `local` (or
/// not bound) sending to `dest`.
fn source_ip(net: &Net, host: Host, local: Option<&Addr>, dest: &SocketAddr) -> IpAddr {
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
    let mapped = addr
        .as_socket_ipv6()
        .is_some_and(|a| a.ip().to_ipv4_mapped().is_some());
    let addr = Addr::from_sock(addr)?;
    let socket = st.socket(h)?;
    if socket.local.is_some() {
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
            if host != Host::ROOT && st.net.route(host, &Addr::Inet(a)) != host {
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
            st.fs().make_socket_node(&path, now)?;
            Addr::Unix(Some(path))
        }
        Addr::Unix(None) => Addr::Unix(None),
    };
    st.net.bound.insert((kind, host, addr.clone()), h);
    st.socket_mut(h)?.local = Some(addr);
    Ok(())
}

fn autobind(st: &mut State, h: SimHandle, dest: Option<&Addr>) -> io::Result<()> {
    let socket = st.socket(h)?;
    if socket.local.is_some() {
        return Ok(());
    }
    if socket.is_unix() {
        st.socket_mut(h)?.local = Some(Addr::Unix(None));
        return Ok(());
    }
    let (kind, host) = (socket.kind, socket.host);
    let ip = match dest {
        // A connected stream reports the address its peers see.
        Some(Addr::Inet(d)) if kind == Kind::Stream => source_ip(&st.net, host, None, d),
        _ => match socket.family {
            libc::AF_INET6 => IpAddr::V6(Ipv6Addr::UNSPECIFIED),
            _ => IpAddr::V4(Ipv4Addr::UNSPECIFIED),
        },
    };
    let dual = ip.is_unspecified() && ip.is_ipv6() && socket.dual_stack();
    st.net.expire_time_wait(st.now);
    let port = st.net.ephemeral_port(kind, host, ip, dual)?;
    st.net.picked_port.insert(h);
    if dual {
        st.net.dual_stack.insert(h);
    }
    let addr = Addr::Inet(SocketAddr::new(ip, port));
    st.net.bound.insert((kind, host, addr.clone()), h);
    st.socket_mut(h)?.local = Some(addr);
    Ok(())
}

pub(crate) fn listen(st: &mut State, h: SimHandle) -> io::Result<()> {
    let socket = st.socket(h)?;
    if socket.kind != Kind::Stream {
        return Err(errno(libc::EOPNOTSUPP));
    }
    if matches!(socket.state, SocketState::Listening { .. }) {
        return Ok(());
    }
    autobind(st, h, None)?;
    let socket = st.socket_mut(h)?;
    let local = socket.local.clone().expect("bound");
    let host = socket.host;
    socket.state = SocketState::Listening {
        queue: VecDeque::new(),
        waker: None,
        accept: None,
    };
    if !st.net.is_member(h) {
        st.net.listeners.insert((host, local), h);
    }
    Ok(())
}

pub(crate) fn accept(
    st: &mut State,
    cx: &mut OpCx<'_>,
    h: SimHandle,
) -> Poll<io::Result<(SimHandle, SockAddr)>> {
    let socket = st.socket_mut(h)?;
    let SocketState::Listening {
        queue,
        waker,
        accept,
    } = &mut socket.state
    else {
        return Poll::Ready(Err(errno(libc::EINVAL)));
    };
    match queue.pop_front() {
        Some((conn, from)) => {
            *accept = None;
            let name = st.socket(h)?.name(&from);
            Poll::Ready(Ok((conn, name)))
        }
        None => {
            *waker = Some(cx.waker().clone());
            *accept = Some(cx.id());
            Poll::Pending
        }
    }
}

pub(crate) fn connect(
    st: &mut State,
    cx: &mut OpCx<'_>,
    h: SimHandle,
    addr: &SockAddr,
) -> Poll<io::Result<()>> {
    let dest = Addr::from_sock(addr)?;
    let socket = st.socket_mut(h)?;
    match &mut socket.state {
        SocketState::Dgram(_) => {
            // A datagram connect only sets the default peer.
            autobind(st, h, Some(&dest))?;
            st.socket_mut(h)?.peer = Some(dest);
            Poll::Ready(Ok(()))
        }
        SocketState::Connecting { op, waker, result } => match result.take() {
            // Only a failure is left here; success turns the socket into a stream.
            Some(err) => {
                socket.state = SocketState::Idle;
                Poll::Ready(Err(err))
            }
            None => {
                *op = cx.id();
                *waker = cx.waker().clone();
                Poll::Pending
            }
        },
        SocketState::Stream(stream) if stream.connect_pending => {
            stream.connect_pending = false;
            Poll::Ready(Ok(()))
        }
        SocketState::Stream(_) => Poll::Ready(Err(errno(libc::EISCONN))),
        SocketState::Listening { .. } => Poll::Ready(Err(errno(libc::EINVAL))),
        SocketState::Idle => {
            if socket.is_unix() {
                let Addr::Unix(Some(path)) = &dest else {
                    return Poll::Ready(Err(errno(libc::EINVAL)));
                };
                // Missing path: ENOENT now, as the kernel resolves it at once.
                if !st.fs().exists(path) {
                    return Poll::Ready(Err(errno(libc::ENOENT)));
                }
            }
            autobind(st, h, Some(&dest))?;
            let socket = st.socket_mut(h)?;
            socket.peer = Some(dest.clone());
            let from = socket.local.clone().expect("bound");
            let host = socket.host;
            let to_host = st.net.route(host, &dest);
            let socket = st.socket_mut(h)?;
            socket.state = SocketState::Connecting {
                op: cx.id(),
                waker: cx.waker().clone(),
                result: None,
            };
            transmit(
                st,
                h,
                Packet::Syn {
                    client: h,
                    from,
                    to: dest,
                    to_host,
                },
            );
            if let Some(timeout) = st.config.connect_timeout
                && !st.socket(h)?.is_unix()
            {
                let key = st.schedule(st.now + timeout, Event::ConnectTimeout(h));
                st.net.connect_timeouts.insert(h, key);
            }
            // A Unix connect completes at once.
            let socket = st.socket_mut(h)?;
            match &mut socket.state {
                SocketState::Stream(s) if s.connect_pending => {
                    s.connect_pending = false;
                    Poll::Ready(Ok(()))
                }
                SocketState::Connecting { result, .. } if result.is_some() => {
                    let err = result.take().expect("checked");
                    socket.state = SocketState::Idle;
                    Poll::Ready(Err(err))
                }
                _ => Poll::Pending,
            }
        }
    }
}

/// The connect timeout of socket `h` expired while its connect waited for
/// the handshake: the connect fails with `ETIMEDOUT`. A SYN-ACK that arrives
/// later is answered with a RST.
pub(crate) fn connect_timed_out(st: &mut State, h: SimHandle) {
    // A handshake that ended removed its timeout from the queue.
    st.net.connect_timeouts.remove(&h);
    if let Ok(Socket {
        state: SocketState::Connecting { waker, result, .. },
        ..
    }) = st.socket_mut(h)
        && result.is_none()
    {
        *result = Some(errno(libc::ETIMEDOUT));
        waker.wake_by_ref();
    }
}

pub(crate) fn cancel(st: &mut State, op: OpId) {
    // A cancelled connect aborts the attempt; the socket is unusable after.
    let aborted = st.objects.iter().find_map(|(h, o)| match o {
        Object::Socket(Socket {
            state: SocketState::Connecting { op: o, .. },
            ..
        }) if *o == op => Some(*h),
        _ => None,
    });
    if let Some(h) = aborted
        && let Ok(socket) = st.socket_mut(h)
    {
        socket.state = SocketState::Connecting {
            op,
            waker: Waker::noop().clone(),
            result: Some(errno(libc::ECONNABORTED)),
        };
        clear_connect_timeout(st, h);
    }
    cancel_accept(st, op);
}

/// A cancelled accept may still take a connection, as on io_uring when one
/// arrives just as the op is cancelled: the driver then closes it, and the
/// client sees it close. With the probability of
/// [`Builder::cancelled_accept_lands`](crate::Builder::cancelled_accept_lands),
/// the head of the queue is taken and closed. Draws only when the queue
/// holds a connection and the fault is on.
fn cancel_accept(st: &mut State, op: OpId) {
    let listener = st.objects.iter_mut().find_map(|(h, o)| match o {
        Object::Socket(Socket {
            state:
                SocketState::Listening {
                    queue,
                    waker,
                    accept,
                },
            ..
        }) if *accept == Some(op) => {
            *accept = None;
            *waker = None;
            Some((*h, !queue.is_empty()))
        }
        _ => None,
    });
    let Some((h, queued)) = listener else {
        return;
    };
    let p = st
        .net
        .faults
        .cancelled_accept_lands
        .unwrap_or(st.config.cancelled_accept_lands);
    if !queued || !st.chance(RandomStream::Net, p) {
        return;
    }
    let taken = match st.socket_mut(h) {
        Ok(Socket {
            state: SocketState::Listening { queue, .. },
            ..
        }) => queue.pop_front(),
        _ => None,
    };
    if let Some((conn, _)) = taken {
        st.close_object(conn, true);
    }
}

/// A connect of `h` that was abandoned leaves the socket idle, as a failed
/// connect does, so that it can try again.
pub(crate) fn reset_aborted(st: &mut State, h: SimHandle) {
    if let Ok(socket) = st.socket_mut(h)
        && matches!(socket.state, SocketState::Connecting { .. })
    {
        socket.state = SocketState::Idle;
    }
}

/// The connect of `h` no longer waits for its handshake: drop its timeout.
fn clear_connect_timeout(st: &mut State, h: SimHandle) {
    if let Some(key) = st.net.connect_timeouts.remove(&h) {
        st.events.remove(&key);
    }
}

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
    st.socket_mut(h)?.setsockopt(level, name, value)?;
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

impl Socket {
    fn int_option(&self, key: (i32, i32)) -> i32 {
        self.options
            .get(&key)
            .cloned()
            .or_else(|| default_option(key))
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

    /// The keep-alive settings of a connection that may still probe its peer.
    fn probing(&self) -> Option<(Duration, Duration, u32)> {
        match &self.state {
            SocketState::Stream(s) if s.peer.is_some() && !s.reset && !s.eof => self.keepalive(),
            _ => None,
        }
    }
}

/// (Re)schedule the keep-alive of socket `h`: its next probe is due once the
/// peer has been silent for the idle time, or one interval after an
/// unanswered probe. Without keep-alive, nothing is scheduled.
fn arm_keepalive(st: &mut State, h: SimHandle) {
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

fn clear_keepalive(st: &mut State, h: SimHandle) {
    if let Some(key) = st.net.keepalives.remove(&h) {
        st.events.remove(&key);
    }
}

/// The peer of `h` was heard from: keep-alive starts counting again.
fn heard(st: &mut State, h: SimHandle) {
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
        if let Some(w) = s.reader.take() {
            w.wake();
        }
        wake_writer(s);
        return;
    }
    match probe(st, h) {
        Probe::Answered => heard(st, h),
        Probe::Reset => {
            arrive(st, Packet::Rst { to: h });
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

pub(crate) fn shutdown(st: &mut State, h: SimHandle, how: Shutdown) -> io::Result<()> {
    let socket = st.socket_mut(h)?;
    let SocketState::Stream(stream) = &mut socket.state else {
        return Err(errno(libc::ENOTCONN));
    };
    if matches!(how, Shutdown::Read | Shutdown::Both) {
        stream.read_shut = true;
        if let Some(w) = stream.reader.take() {
            w.wake();
        }
    }
    if matches!(how, Shutdown::Write | Shutdown::Both) && !stream.write_shut {
        stream.write_shut = true;
        stream.fin_first = !stream.eof;
        if let Some(peer) = stream.peer {
            transmit(
                st,
                h,
                Packet::Fin {
                    to: peer,
                    closed: false,
                },
            );
        }
    }
    Ok(())
}

/// Drop a socket without telling anyone, as on a power loss: its address is
/// free again and its peers keep a half-open connection until they time out.
/// Connections waiting to be accepted vanish too.
pub(crate) fn forget(st: &mut State, h: SimHandle, socket: Socket) {
    clear_connect_timeout(st, h);
    clear_keepalive(st, h);
    if let Some(local) = &socket.local {
        st.net.unbind(socket.kind, socket.host, local, h);
    }
    st.net.programs.remove(&h);
    if let SocketState::Listening { queue, .. } = socket.state {
        for (conn, _) in queue {
            st.remove_object(conn);
        }
    }
}

pub(crate) fn close(st: &mut State, h: SimHandle, socket: Socket) {
    clear_connect_timeout(st, h);
    clear_keepalive(st, h);
    let unix = socket.is_unix();
    // `SO_LINGER` with a zero timeout aborts: a RST, and no TIME_WAIT.
    let abort = socket.lingers_zero();
    let mut socket = socket;
    release_local(st, h, &mut socket);
    st.net.programs.remove(&h);
    match socket.state {
        SocketState::Listening { queue, .. } => {
            // Connections nobody accepted are reset.
            for (conn, _) in queue {
                if let Some(Object::Socket(s)) = st.remove_object(conn) {
                    close_stream(st, socket.host, unix, s.state, true);
                }
            }
        }
        state @ SocketState::Stream(_) => close_stream(st, socket.host, unix, state, abort),
        _ => {}
    }
}

/// Socket `h` is closing: its address goes, or stays held in TIME_WAIT,
/// as Linux decides at `close(2)`. Done once: the socket keeps no local
/// address after.
fn release_local(st: &mut State, h: SimHandle, socket: &mut Socket) {
    if socket.local.is_none() {
        return;
    }
    // `SO_LINGER` with a zero timeout aborts: no TIME_WAIT.
    if !socket.lingers_zero() {
        enter_time_wait(st, h, socket);
    }
    if let Some(local) = socket.local.take() {
        st.net.unbind(socket.kind, socket.host, &local, h);
    }
}

/// The program closed the last fd of socket `h`: release its address now,
/// before `close(2)` returns, as Linux does. The world's close, which the
/// driver reports when it next runs, does the rest: FIN or RST, and the
/// connections waiting to be accepted.
pub(crate) fn release_on_close(st: &mut State, h: SimHandle) {
    if !matches!(st.objects.get(&h), Some(Object::Socket(_))) {
        return;
    }
    let Some(Object::Socket(mut socket)) = st.objects.remove(&h) else {
        return;
    };
    release_local(st, h, &mut socket);
    st.objects.insert(h, Object::Socket(socket));
}

/// Socket `h` is closing: when it closes a TCP connection first, with a FIN
/// rather than a RST, its address stays held: in FIN_WAIT until the peer's
/// FIN arrives ([`peer_fin_after_close`]), then in TIME_WAIT for the
/// configured time. A FIN that arrived before the close starts TIME_WAIT
/// now.
fn enter_time_wait(st: &mut State, h: SimHandle, socket: &Socket) {
    let Some(duration) = st.config.time_wait else {
        return;
    };
    let (Some(Addr::Inet(addr)), SocketState::Stream(stream)) = (&socket.local, &socket.state)
    else {
        return;
    };
    let first = if stream.write_shut {
        stream.fin_first
    } else {
        !stream.eof
    };
    // Unread data turns the close into a RST.
    let fin = stream.inbox.is_empty() && !stream.reset && !stream.timed_out;
    if socket.kind != Kind::Stream || stream.peer.is_none() || !first || !fin {
        return;
    }
    st.net.expire_time_wait(st.now);
    st.net.time_wait.push(TimeWait {
        host: socket.host,
        addr: *addr,
        dual: st.net.dual_stack.contains(&h),
        reuse_addr: socket.reuse_addr(),
        reuse_port: socket.reuse_port(),
        conn: h,
        fin_received: stream.eof,
        until: st.now
            + if stream.eof {
                duration
            } else {
                FIN_WAIT_TIMEOUT
            },
    });
}

/// The peer's FIN reached `conn`, a socket that closed first: its
/// connection leaves FIN_WAIT for TIME_WAIT, which starts now.
fn peer_fin_after_close(st: &mut State, conn: SimHandle) {
    let (now, duration) = (st.now, st.config.time_wait);
    if let Some(t) = st
        .net
        .time_wait
        .iter_mut()
        .find(|t| t.conn == conn && !t.fin_received && t.until > now)
        && let Some(duration) = duration
    {
        t.fin_received = true;
        t.until = now + duration;
    }
}

/// What reached a socket after it closed first.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Late {
    Reset,
    Data,
}

/// A RST or data reached `conn`, a socket that closed first. As in Linux,
/// a RST ends its connection in FIN_WAIT or TIME_WAIT (`tcp_rfc1337` is off
/// by default), and data ends it in FIN_WAIT, where nothing more can be
/// read: its address is free.
fn abort_after_close(st: &mut State, conn: SimHandle, late: Late) {
    st.net
        .time_wait
        .retain(|t| t.conn != conn || (t.fin_received && late == Late::Data));
}

fn close_stream(st: &mut State, src: Host, unix: bool, state: SocketState, force_reset: bool) {
    let SocketState::Stream(stream) = state else {
        return;
    };
    let Some(peer) = stream.peer else { return };
    // Closing with unread data resets the connection, as Linux does.
    if force_reset || !stream.inbox.is_empty() {
        transmit_from(st, src, unix, stream.last_arrival, Packet::Rst { to: peer });
    } else {
        transmit_from(
            st,
            src,
            unix,
            stream.last_arrival,
            Packet::Fin {
                to: peer,
                closed: true,
            },
        );
    }
}

pub(crate) fn send(
    st: &mut State,
    cx: &mut OpCx<'_>,
    h: SimHandle,
    bufs: &[IoSlice<'_>],
    control: &[u8],
    addr: Option<&SockAddr>,
) -> Poll<io::Result<usize>> {
    let mut limit = usize::MAX;
    let len: usize = bufs.iter().map(|b| b.len()).sum();
    let socket = st.socket(h)?;
    if let SocketState::Stream(stream) = &socket.state
        && !(stream.write_shut || stream.reset || (socket.is_unix() && stream.peer_closed))
        && let Some(peer) = stream.peer
        && len > 0
    {
        // The bytes fit while this socket's send buffer and the peer's
        // receive buffer have room. Like TCP, a write does not trickle into
        // a nearly full pair: it waits until the peer has read enough to
        // free half of it, or all the write needs.
        let rcvbuf = st.socket(peer).map_or_else(
            |_| socket.buffer(libc::SO_RCVBUF),
            |p| p.buffer(libc::SO_RCVBUF),
        );
        let capacity = socket.buffer(libc::SO_SNDBUF) + rcvbuf;
        let room = capacity.saturating_sub(stream.unread);
        if room < len.min(capacity / 2).max(1) {
            if let Some(s) = stream_mut(st, h) {
                s.writer = Some(cx.waker().clone());
            }
            return Poll::Pending;
        }
        limit = room;
    }
    // Copy only what is sent: a large write may be offered many times.
    let mut data = Vec::with_capacity(len.min(limit));
    for buf in bufs {
        let take = buf.len().min(limit - data.len());
        data.extend_from_slice(&buf[..take]);
    }
    Poll::Ready(send_now(st, h, data, control, addr))
}

fn send_now(
    st: &mut State,
    h: SimHandle,
    data: Vec<u8>,
    control: &[u8],
    addr: Option<&SockAddr>,
) -> io::Result<usize> {
    let socket = st.socket(h)?;
    let unix = socket.is_unix();
    match &socket.state {
        SocketState::Dgram(_) => {
            let dest = match addr {
                Some(a) => Addr::from_sock(a)?,
                None => socket
                    .peer
                    .clone()
                    .ok_or_else(|| errno(libc::EDESTADDRREQ))?,
            };
            autobind(st, h, Some(&dest))?;
            let socket = st.socket(h)?;
            let tos = socket.send_tos(control);
            let to_host = st.net.route(socket.host, &dest);
            let from = match (&socket.local, &dest) {
                (local, Addr::Inet(d)) => {
                    let port = match local {
                        Some(Addr::Inet(l)) => l.port(),
                        _ => 0,
                    };
                    let ip = source_ip(&st.net, socket.host, local.as_ref(), d);
                    Addr::Inet(SocketAddr::new(ip, port))
                }
                (local, Addr::Unix(_)) => local.clone().unwrap_or(Addr::Unix(None)),
            };
            // A rebound NAT sends what leaves the machine from its own address.
            let from = match from {
                Addr::Inet(a) if to_host != socket.host => {
                    Addr::Inet(st.net.nat_out.get(&(socket.host, a)).copied().unwrap_or(a))
                }
                other => other,
            };
            let len = data.len();
            transmit(
                st,
                h,
                Packet::Datagram {
                    sender: h,
                    from,
                    to: dest,
                    to_host,
                    data,
                    tos,
                },
            );
            Ok(len)
        }
        SocketState::Stream(stream) => {
            if stream.write_shut || stream.reset || (unix && stream.peer_closed) {
                return Err(errno(libc::EPIPE));
            }
            let Some(peer) = stream.peer else {
                return Err(errno(libc::ENOTCONN));
            };
            let len = data.len();
            let before = match stream_mut(st, h) {
                Some(s) => {
                    s.unread += len;
                    s.last_arrival
                }
                None => Duration::ZERO,
            };
            // TCP accepts the first write after the peer closed; the closed
            // peer answers it with a RST, which fails the writes after.
            transmit(
                st,
                h,
                Packet::Data {
                    from: h,
                    to: peer,
                    data,
                },
            );
            // The packet's one-way trip, and its ACK's back, if it is on its way:
            // a packet held by a partition leaves the arrival time as it was.
            let now = st.now;
            if let Some(s) = stream_mut(st, h) {
                let moving = s.last_arrival != before && s.last_arrival > now;
                let rtt = moving.then(|| (s.last_arrival - now) * 2);
                s.counters.sent(len, rtt);
            }
            Ok(len)
        }
        _ => Err(errno(libc::ENOTCONN)),
    }
}

pub(crate) fn recv(
    st: &mut State,
    cx: &mut OpCx<'_>,
    h: SimHandle,
    bufs: &mut [&mut [u8]],
    control: &mut [u8],
    flags: RecvFlags,
) -> Poll<io::Result<RecvMeta>> {
    // A stream read returns some of what has arrived, as segments come in:
    // how much is drawn from the seed.
    let ready = match &st.socket(h)?.state {
        SocketState::Stream(stream) => {
            let room: usize = bufs.iter().map(|b| b.len()).sum();
            stream
                .inbox
                .len()
                .min(room)
                .min(st.config.max_read_chunk.max(1))
        }
        _ => 0,
    };
    let limit = match ready {
        0 | 1 => ready,
        n => 1 + st.shared.below(RandomStream::Net, n as u64) as usize,
    };
    let socket = st.socket_mut(h)?;
    let family = socket.family;
    let peek = flags.contains(RecvFlags::PEEK);
    let options = &socket.options;
    match &mut socket.state {
        SocketState::Stream(stream) => {
            if !stream.inbox.is_empty() {
                let mut n = 0;
                'fill: for buf in bufs.iter_mut() {
                    for b in buf.iter_mut() {
                        if n == limit {
                            break 'fill;
                        }
                        *b = stream.inbox[n];
                        n += 1;
                    }
                }
                if !peek {
                    stream.inbox.drain(..n);
                    let peer = stream.peer;
                    read_by_peer(st, peer, n);
                }
                return Poll::Ready(Ok(RecvMeta::new(n)));
            }
            if stream.reset && !stream.reset_reported {
                stream.reset_reported = true;
                let code = if stream.timed_out {
                    libc::ETIMEDOUT
                } else {
                    libc::ECONNRESET
                };
                return Poll::Ready(Err(errno(code)));
            }
            if stream.eof || stream.read_shut || stream.reset {
                return Poll::Ready(Ok(RecvMeta::new(0)));
            }
            stream.reader = Some(cx.waker().clone());
            Poll::Pending
        }
        SocketState::Dgram(dgram) => {
            if let Some(e) = dgram.error.take() {
                return Poll::Ready(Err(errno(e)));
            }
            let Some(received) = (if peek {
                dgram.inbox.front().cloned()
            } else {
                dgram.inbox.pop_front()
            }) else {
                dgram.reader = Some(cx.waker().clone());
                return Poll::Pending;
            };
            let data = &received.data;
            let mut n = 0;
            for buf in bufs.iter_mut() {
                let take = (data.len() - n).min(buf.len());
                buf[..take].copy_from_slice(&data[n..n + take]);
                n += take;
            }
            let mut flags = ReturnFlags::empty();
            if n < data.len() {
                flags |= ReturnFlags::TRUNC;
            }
            let (control_len, truncated) = recv_control(options, &received, control);
            if truncated {
                flags |= ReturnFlags::CTRUNC;
            }
            Poll::Ready(Ok(RecvMeta {
                len: n,
                addr: Some(named_by(family, &received.from)),
                control_len,
                flags,
            }))
        }
        SocketState::Connecting { .. } | SocketState::Idle | SocketState::Listening { .. } => {
            Poll::Ready(Err(errno(libc::ENOTCONN)))
        }
    }
}

/// A packet on its way through the network.
pub(crate) enum Packet {
    Syn {
        client: SimHandle,
        from: Addr,
        to: Addr,
        to_host: Host,
    },
    SynAck {
        client: SimHandle,
        result: io::Result<SimHandle>,
    },
    Data {
        from: SimHandle,
        to: SimHandle,
        data: Vec<u8>,
    },
    Fin {
        to: SimHandle,
        closed: bool,
    },
    Rst {
        to: SimHandle,
    },
    Datagram {
        sender: SimHandle,
        from: Addr,
        to: Addr,
        to_host: Host,
        data: Vec<u8>,
        tos: u8,
    },
}

/// A hash of a sender's address that is the same in every run.
fn flow_hash(from: &Addr) -> u64 {
    format!("{from:?}")
        .bytes()
        .fold(0xcbf2_9ce4_8422_2325, |h, b| {
            (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3)
        })
}

/// Send a packet from socket `from`. A stream's packets arrive in the order
/// they were sent; so do a socket's datagrams, unless reordering is on.
fn transmit(st: &mut State, from: SimHandle, packet: Packet) {
    let (src, unix, after) = match st.objects.get(&from) {
        Some(Object::Socket(s)) => (
            s.host,
            s.is_unix(),
            match &s.state {
                SocketState::Stream(x) => x.last_arrival,
                SocketState::Dgram(d) => d.last_arrival,
                _ => Duration::ZERO,
            },
        ),
        _ => (st.host, false, Duration::ZERO),
    };
    let at = transmit_from(st, src, unix, after, packet);
    match st.socket_mut(from).map(|s| &mut s.state) {
        Ok(SocketState::Stream(s)) => s.last_arrival = at,
        Ok(SocketState::Dgram(d)) => d.last_arrival = at,
        _ => {}
    }
}

fn is_unix(st: &State, h: SimHandle) -> bool {
    st.socket(h).is_ok_and(Socket::is_unix)
}

/// The host a packet is for, if its socket still exists.
fn dest_host(st: &State, packet: &Packet) -> Option<Host> {
    match packet {
        Packet::Syn { to_host, .. } | Packet::Datagram { to_host, .. } => Some(*to_host),
        Packet::SynAck { client: to, .. }
        | Packet::Data { to, .. }
        | Packet::Fin { to, .. }
        | Packet::Rst { to } => st
            .socket(*to)
            .ok()
            .map(|s| s.host)
            .or_else(|| st.net.closing_host(*to)),
    }
}

/// Send a packet from host `src` that arrives no earlier than `after`, and
/// return when it arrives (`after` if it does not). A Unix socket packet is
/// local to the kernel: it arrives at once.
///
/// The faults of the link apply here, to packets as they are sent: a
/// partition holds stream packets until it heals and drops datagrams; a
/// clogged link delays delivery until the clog ends; extra latency adds to
/// the drawn one; datagrams may be lost, duplicated or reordered. Packets
/// already on their way are not affected.
fn transmit_from(
    st: &mut State,
    src: Host,
    unix: bool,
    after: Duration,
    packet: Packet,
) -> Duration {
    if unix {
        arrive(st, packet);
        return st.now;
    }
    if let Packet::Datagram { data, .. } = &packet {
        st.net.digest_datagram(data);
    }
    let dst = dest_host(st, &packet).unwrap_or(src);
    let link = (src, dst);
    let datagram = matches!(packet, Packet::Datagram { .. });
    if src != dst && st.net.faults.blocked.contains(&link) {
        // TCP retransmits until the link heals; a datagram is gone.
        if !datagram {
            st.net.faults.held.push((link, packet));
        }
        return after;
    }
    if datagram && st.lose_datagram() {
        return after;
    }
    let faults = &st.net.faults;
    let extra = faults.latency.get(&link).copied().unwrap_or_default();
    let clogged = faults.clogged.get(&link).copied().unwrap_or_default();
    let floor = faults.floor.get(&link).copied().unwrap_or_default();
    let (reorder, duplicate) = (faults.udp_reorder, faults.udp_duplicate);
    let at = (st.now + st.net_delay() + extra).max(clogged).max(floor);
    let reordered = datagram && st.chance(RandomStream::Net, reorder);
    if datagram
        && st.chance(RandomStream::Net, duplicate)
        && let Packet::Datagram {
            sender,
            from,
            to,
            to_host,
            data,
            tos,
        } = &packet
    {
        let copy = Packet::Datagram {
            sender: *sender,
            from: from.clone(),
            to: to.clone(),
            to_host: *to_host,
            data: data.clone(),
            tos: *tos,
        };
        let at = (st.now + st.net_delay() + extra).max(clogged).max(floor);
        st.schedule(at, Event::Net(copy));
    }
    if reordered {
        // It keeps the time it drew, ahead of or behind the socket's other
        // datagrams, and does not hold back the ones after it.
        st.schedule(at, Event::Net(packet));
        return after;
    }
    let at = at.max(after);
    st.schedule(at, Event::Net(packet));
    let last = st.net.faults.last.entry(link).or_default();
    *last = (*last).max(at);
    at
}

/// Send the packets a partition held on `link`, or on every link, in the
/// order they were sent, after everything already on its way over the link.
fn release(st: &mut State, link: Option<(Host, Host)>) {
    let held = std::mem::take(&mut st.net.faults.held);
    let (now, mut keep) = (st.now, Vec::new());
    for (l, packet) in held {
        if link.is_some_and(|link| link != l) || st.net.faults.blocked.contains(&l) {
            keep.push((l, packet));
            continue;
        }
        let faults = &mut st.net.faults;
        let at = faults.last.get(&l).copied().unwrap_or_default().max(now);
        faults.floor.insert(l, at);
        faults.last.insert(l, at);
        st.schedule(at, Event::Net(packet));
    }
    st.net.faults.held.extend(keep);
}

/// The faults on the links between hosts. A link is one direction.
#[derive(Default)]
pub(crate) struct Faults {
    blocked: BTreeSet<(Host, Host)>,
    clogged: BTreeMap<(Host, Host), Duration>,
    latency: BTreeMap<(Host, Host), Duration>,
    // Stream packets a partition holds, in the order they were sent.
    held: Vec<((Host, Host), Packet)>,
    // When the last packet sent over a link arrives, and the earliest any
    // new one may: after the packets released by a heal.
    last: BTreeMap<(Host, Host), Duration>,
    floor: BTreeMap<(Host, Host), Duration>,
    pub(crate) udp_loss: Option<f64>,
    udp_duplicate: f64,
    udp_reorder: f64,
    pub(crate) cancelled_accept_lands: Option<f64>,
}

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
        if let Some(s) = stream_mut(st, h)
            && !s.reset
        {
            s.reset = true;
            s.peer_closed = true;
            s.inbox.clear();
            if let Some(w) = s.reader.take() {
                w.wake();
            }
            wake_writer(s);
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

/// The receiver of `sender`'s bytes read (or dropped) `n` of them: they
/// leave the sender's buffers, and a write waiting for room may go on.
fn read_by_peer(st: &mut State, sender: Option<SimHandle>, n: usize) {
    if let Some(s) = sender.and_then(|h| stream_mut(st, h)) {
        s.unread = s.unread.saturating_sub(n);
        wake_writer(s);
    }
}

fn wake_writer(s: &mut Stream) {
    if let Some(w) = s.writer.take() {
        w.wake();
    }
}

fn stream_mut(st: &mut State, h: SimHandle) -> Option<&mut Stream> {
    match st.objects.get_mut(&h) {
        Some(Object::Socket(Socket {
            state: SocketState::Stream(s),
            ..
        })) => Some(s),
        _ => None,
    }
}

/// A packet reaches its destination.
pub(crate) fn arrive(st: &mut State, packet: Packet) {
    match packet {
        Packet::Syn {
            client,
            from,
            to,
            to_host,
        } => {
            let listener = st
                .net
                .listeners
                .get(&(to_host, to.clone()))
                .copied()
                .or_else(|| match &to {
                    Addr::Inet(_) => st.net.lookup(Kind::Stream, to_host, &to),
                    Addr::Unix(_) => None,
                });
            // A `SO_REUSEPORT` group spreads connections over its listening
            // sockets: by its program, run on the SYN's (empty) payload, or
            // at random.
            let listener = listener.and_then(|l| {
                let ready: Vec<_> = st
                    .net
                    .group(l)
                    .into_iter()
                    .filter(|c| {
                        matches!(
                            st.socket(*c),
                            Ok(Socket {
                                state: SocketState::Listening { .. },
                                ..
                            })
                        )
                    })
                    .collect();
                if let Some(steered) = st.net.steer(l, &ready, &[]) {
                    return Some(steered);
                }
                match ready.len() {
                    0 => None,
                    1 => Some(ready[0]),
                    n => Some(ready[st.shared.below(RandomStream::Net, n as u64) as usize]),
                }
            });
            let result = match listener {
                Some(l) => {
                    let local = match (&to, st.socket(l).ok().and_then(|s| s.local.clone())) {
                        (Addr::Inet(dialed), _) => Addr::Inet(*dialed),
                        (Addr::Unix(_), local) => local.unwrap_or(Addr::Unix(None)),
                    };
                    let server = Socket {
                        host: to_host,
                        family: st.socket(l).map(|s| s.family).unwrap_or(libc::AF_INET),
                        kind: Kind::Stream,
                        protocol: st.socket(l).map(|s| s.protocol).unwrap_or(0),
                        local: Some(local),
                        peer: Some(from.clone()),
                        // An accepted socket takes the listener's options,
                        // buffer sizes included.
                        options: st.socket(l).map(|s| s.options.clone()).unwrap_or_default(),
                        state: SocketState::Stream(Stream {
                            peer: Some(client),
                            last_arrival: st.now,
                            last_heard: st.now,
                            counters: Counters::new(st.now),
                            ..Default::default()
                        }),
                    };
                    let conn = st.new_handle(Object::Socket(server));
                    st.inherit_owner(conn, l);
                    arm_keepalive(st, conn);
                    if let Ok(Socket {
                        state: SocketState::Listening { queue, waker, .. },
                        ..
                    }) = st.socket_mut(l)
                    {
                        queue.push_back((conn, from));
                        if let Some(w) = waker.take() {
                            w.wake();
                        }
                    }
                    Ok(conn)
                }
                None => Err(errno(libc::ECONNREFUSED)),
            };
            let server = result.as_ref().ok().copied();
            let unix = matches!(to, Addr::Unix(_));
            let at = transmit_from(
                st,
                to_host,
                unix,
                Duration::ZERO,
                Packet::SynAck { client, result },
            );
            // What the server sends goes out after its SYN-ACK.
            if let Some(server) = server
                && let Some(s) = stream_mut(st, server)
            {
                s.last_arrival = at;
            }
        }
        Packet::SynAck { client, result } => match st.socket_mut(client) {
            Ok(
                socket @ Socket {
                    state: SocketState::Connecting { result: None, .. },
                    ..
                },
            ) => {
                let SocketState::Connecting { waker, .. } = std::mem::replace(
                    &mut socket.state,
                    SocketState::Connecting {
                        op: OpId::new(0),
                        waker: Waker::noop().clone(),
                        result: None,
                    },
                ) else {
                    unreachable!()
                };
                match result {
                    Ok(server) => {
                        socket.state = SocketState::Stream(Stream {
                            peer: Some(server),
                            connect_pending: true,
                            ..Default::default()
                        });
                    }
                    Err(e) => {
                        socket.state = SocketState::Connecting {
                            op: OpId::new(0),
                            waker: Waker::noop().clone(),
                            result: Some(e),
                        };
                    }
                }
                waker.wake();
                clear_connect_timeout(st, client);
                heard(st, client);
                // Established now, when the SYN-ACK arrives.
                let now = st.now;
                if let Some(s) = stream_mut(st, client) {
                    s.counters = Counters::new(now);
                }
                arm_keepalive(st, client);
            }
            _ => {
                // The client gave up or closed: reset the server side.
                if let Ok(server) = result {
                    let unix = is_unix(st, server);
                    let host = st.socket(server).map_or(st.host, |s| s.host);
                    transmit_from(st, host, unix, Duration::ZERO, Packet::Rst { to: server });
                }
            }
        },
        Packet::Data { from, to, data } => {
            match st.objects.get_mut(&to) {
                Some(Object::Socket(Socket {
                    state: SocketState::Stream(s),
                    ..
                })) => {
                    if s.reset {
                        return;
                    }
                    let len = data.len();
                    s.counters.received(len);
                    s.inbox.extend(data);
                    if let Some(w) = s.reader.take() {
                        w.wake();
                    }
                    // The receiver hears its peer, and its ACK tells the sender
                    // it is alive.
                    heard(st, to);
                    heard(st, from);
                    if let Some(sender) = stream_mut(st, from) {
                        sender.counters.acked(len);
                    }
                }
                Some(Object::Socket(Socket {
                    state: SocketState::Connecting { .. },
                    ..
                })) => {
                    // Data that overtook the handshake is lost; its bytes
                    // leave the sender's buffers.
                    read_by_peer(st, Some(from), data.len());
                }
                _ => {
                    // The receiver is gone: answer with a RST.
                    abort_after_close(st, to, Late::Data);
                    let unix = is_unix(st, from);
                    let host = st.socket(from).map_or(st.host, |s| s.host);
                    transmit_from(st, host, unix, Duration::ZERO, Packet::Rst { to: from });
                }
            }
        }
        Packet::Fin { to, closed } => {
            if let Some(s) = stream_mut(st, to) {
                s.eof = true;
                s.peer_closed |= closed;
                if let Some(w) = s.reader.take() {
                    w.wake();
                }
            } else {
                peer_fin_after_close(st, to);
            }
            heard(st, to);
            // After the peer's FIN, keep-alive has nothing left to watch.
            clear_keepalive(st, to);
        }
        Packet::Rst { to } => {
            if let Some(s) = stream_mut(st, to) {
                s.reset = true;
                s.peer_closed = true;
                if let Some(w) = s.reader.take() {
                    w.wake();
                }
                wake_writer(s);
            } else {
                abort_after_close(st, to, Late::Reset);
            }
            clear_keepalive(st, to);
        }
        Packet::Datagram {
            sender,
            from,
            to,
            to_host,
            data,
            tos,
        } => {
            // A NAT that was rebound passes datagrams to its address on to
            // the socket behind it, and none to the addresses it left or,
            // from other hosts, to the socket's own.
            let (to_host, to) = match &to {
                Addr::Inet(a) => {
                    if let Some((host, inner)) = st.net.nat_in.get(a).copied() {
                        (host, Addr::Inet(inner))
                    } else if st.net.nat_gone.contains(a)
                        || (st.net.nat_out.contains_key(&(to_host, *a))
                            && st.socket(sender).map(|s| s.host).ok() != Some(to_host))
                    {
                        return;
                    } else {
                        (to_host, to)
                    }
                }
                Addr::Unix(_) => (to_host, to),
            };
            let Some(receiver) = st.net.lookup(Kind::Dgram, to_host, &to) else {
                // Port unreachable: only a connected sender hears about it.
                if let Ok(Socket {
                    peer: Some(peer),
                    state: SocketState::Dgram(d),
                    ..
                }) = st.socket_mut(sender)
                    && *peer == to
                {
                    d.error = Some(libc::ECONNREFUSED);
                    if let Some(w) = d.reader.take() {
                        w.wake();
                    }
                }
                return;
            };
            // A `SO_REUSEPORT` group sends a datagram where its program,
            // run on the payload, says, or else keeps each sender on one
            // socket, as Linux hashes the flow.
            let group = st.net.group(receiver);
            let receiver = st
                .net
                .steer(receiver, &group, &data)
                .unwrap_or_else(|| group[(flow_hash(&from) % group.len() as u64) as usize]);
            if let Ok(Socket {
                peer,
                state: SocketState::Dgram(d),
                ..
            }) = st.socket_mut(receiver)
            {
                // A connected socket only takes datagrams from its peer.
                if peer.as_ref().is_some_and(|p| *p != from) {
                    return;
                }
                d.inbox.push_back(Received {
                    data,
                    from,
                    to,
                    tos,
                });
                if let Some(w) = d.reader.take() {
                    w.wake();
                }
            }
        }
    }
}

/// `addr` as a socket of `family` names it: an IPv6 socket names an IPv4
/// address by its IPv4-mapped IPv6 address, as a dual-stack socket does.
fn named_by(family: i32, addr: &Addr) -> SockAddr {
    match addr {
        Addr::Inet(SocketAddr::V4(a)) if family == libc::AF_INET6 => SockAddr::from(
            SocketAddr::new(IpAddr::V6(a.ip().to_ipv6_mapped()), a.port()),
        ),
        _ => addr.to_sock(),
    }
}
