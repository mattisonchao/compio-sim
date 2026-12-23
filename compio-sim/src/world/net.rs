//! The simulated network: TCP and Unix streams, UDP datagrams and a name
//! registry.
//!
//! Every machine has its own addresses, ports, loopback and Unix paths; the
//! code outside any process is one more host. A connection is a pair of
//! sockets that pass packets with a random one-way delay. A
//! stream keeps its bytes in order; datagrams may overtake each other.
//!
//! Faults act on links, one direction each, as packets are sent: partitions
//! (which hold stream packets and drop datagrams), holds (which queue every
//! packet until released), clogs, extra latency, connection resets and
//! random connection failures, and
//! datagram loss, duplication and reordering.

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::ffi::OsStr;
use std::hash::BuildHasherDefault;
use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::os::unix::ffi::OsStrExt;
use std::path::PathBuf;
use std::task::Waker;
use std::time::Duration;

use compio::driver::sim::{OpId, SimHandle};
use socket2::SockAddr;

use super::tcp_info::{Counters, TcpState};
use super::{Host, IdHasher, bpf, errno};

mod arrive;
mod bind;
mod bound;
mod close;
mod connect;
mod control;
mod crossing;
mod failure;
mod faults;
mod flags;
mod hold;
mod latency;
mod log;
mod multicast;
mod options;
mod packet;
mod settings;
mod socket;
mod table;
mod transfer;
mod unix;
mod waiters;

use self::waiters::Waiters;

pub(crate) use self::bind::bind;
pub(crate) use self::close::{close, forget, release_on_close, shutdown};
pub(crate) use self::connect::{
    accept, accept_nonblocking, cancel, connect, connect_nonblocking, connect_timed_out, listen,
    reset_aborted,
};
pub(crate) use self::failure::{set_tcp_failure, set_tcp_failure_between};
pub(crate) use self::faults::{
    add_latency, clog, heal, heal_all, partition, rebind_nat, reset, set_udp_faults,
};
pub(crate) use self::hold::{drop_held, drop_held_from, hold, in_flight, release_hold};
pub(crate) use self::latency::{set_latency, set_latency_between};
pub(crate) use self::log::{deliver, from_env as log_from_env};
pub(crate) use self::options::{attach_program, keepalive_due, set_option};
pub(crate) use self::settings::{
    DEFAULT_TCP_BUFFERS, DEFAULT_UDP_BUFFERS, established, set_ephemeral_ports,
};
pub(crate) use self::transfer::{recv, send};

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
    /// A Unix socket name in Linux's abstract namespace, without its
    /// leading NUL byte: no file system entry, one namespace per machine.
    Abstract(Vec<u8>),
}

impl Addr {
    /// The address `addr` names. The world keeps an IPv4-mapped IPv6 address
    /// (`::ffff:a.b.c.d`) as the IPv4 address it maps, so that an IPv6 socket
    /// reaches IPv4 sockets with it.
    fn from_sock(addr: &SockAddr) -> io::Result<Self> {
        if let Some(a) = addr.as_socket() {
            Ok(Self::Inet(unmapped(a)))
        } else if addr.is_unix() {
            match addr.as_abstract_namespace() {
                Some(name) => Ok(Self::Abstract(name.to_vec())),
                None => Ok(Self::Unix(addr.as_pathname().map(PathBuf::from))),
            }
        } else {
            Err(errno(libc::EAFNOSUPPORT))
        }
    }

    fn to_sock(&self) -> SockAddr {
        match self {
            Self::Inet(a) => SockAddr::from(*a),
            Self::Unix(Some(p)) => SockAddr::unix(p).expect("valid unix path"),
            Self::Unix(None) => unnamed_unix(),
            Self::Abstract(name) => {
                let mut path = vec![0];
                path.extend_from_slice(name);
                SockAddr::unix(OsStr::from_bytes(&path)).expect("valid abstract name")
            }
        }
    }

    /// Whether this is a Unix address, named or not.
    fn is_unix(&self) -> bool {
        match self {
            Self::Unix(_) | Self::Abstract(_) => true,
            Self::Inet(_) => false,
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
    // What `getsockname` still reports of a port a failed connect gave
    // back, as Linux keeps it: the socket is unbound.
    stale_name: Option<Addr>,
    // Whether a route chose the local address on a connect, rather than the
    // program binding it: a later connect may choose another.
    routed: bool,
    // Whether the program ever bound a specific address: from then on, as on
    // Linux, a failed connect never gives the address back.
    addr_locked: bool,
    // The directions (read, write) a TCP socket was shut down in before it
    // connected: Linux records them, though the call fails, and a
    // connection made later starts shut that way.
    idle_shut: (bool, bool),
    // The number of the socket's latest connect attempt, which its SYN and
    // the SYN-ACK carry: a SYN-ACK for an earlier attempt (one aborted or
    // timed out) matches nothing.
    connect_attempt: u64,
    peer: Option<Addr>,
    options: BTreeMap<(i32, i32), Vec<u8>>,
    state: SocketState,
}

enum SocketState {
    Idle,
    Listening {
        queue: VecDeque<(SimHandle, Addr)>,
        // The accept ops waiting on the queue.
        accepts: Waiters,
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
    readers: Waiters,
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
    writers: Waiters,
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
    /// ACK are skipped. Closed both ways, the socket is closed, as on Linux:
    /// a TIME_WAIT the side that closed first leaves is not the socket's.
    fn tcp_state(&self) -> TcpState {
        if self.reset || self.timed_out || self.closed_both_ways() {
            return TcpState::Close;
        }
        match (self.write_shut, self.eof) {
            (false, false) => TcpState::Established,
            (false, true) => TcpState::CloseWait,
            _ => TcpState::FinWait2,
        }
    }

    /// Both sides sent their FIN: as on Linux, the connection is over, and
    /// the socket is no longer connected.
    fn closed_both_ways(&self) -> bool {
        self.write_shut && self.eof
    }

    /// Whether a read reports the reset: one no call has reported yet, unless
    /// it came after the peer's FIN on a TCP stream, which a read sees
    /// instead, as on Linux (`tcp_recvmsg` checks `SOCK_DONE` first): the
    /// error is left for `SO_ERROR` or the next write.
    fn read_reports_reset(&self, unix: bool) -> bool {
        self.reset && !self.reset_reported && (unix || !self.eof)
    }

    /// The error a reset leaves, as Linux's `sk_err`: `ETIMEDOUT` when
    /// keep-alive gave up (`tcp_write_err`, in any state), `EPIPE` for an RST
    /// after the peer's FIN on a TCP stream (`tcp_reset` in CLOSE_WAIT), and
    /// `ECONNRESET` otherwise.
    fn reset_error(&self, unix: bool) -> i32 {
        match (self.timed_out, self.eof && !unix) {
            (true, _) => libc::ETIMEDOUT,
            (false, true) => libc::EPIPE,
            (false, false) => libc::ECONNRESET,
        }
    }
}

/// A datagram waiting to be read.
#[derive(Clone)]
struct Received {
    data: Vec<u8>,
    // The socket that sent it: a Unix receiver names the sender as it is
    // when the datagram is read.
    sender: SimHandle,
    from: Addr,
    to: Addr,
    // The traffic class (TOS) byte the sender set, which carries ECN.
    tos: u8,
}

#[derive(Default)]
struct Dgram {
    inbox: VecDeque<Received>,
    readers: Waiters,
    error: Option<i32>,
    last_arrival: Duration,
    // Shut down for writing: as on Linux, every later send fails with
    // `EPIPE`, connected or not.
    write_shut: bool,
    // A Unix socket shut down for reading: a send to it fails with `EPIPE`.
    read_shut: bool,
    // The socket a Unix datagram socket connected to: as on Linux, the
    // connection is to it, not to its name, which another socket may take.
    unix_peer: Option<SimHandle>,
}

/// Bound addresses and the name registry.
#[derive(Default)]
pub(crate) struct Net {
    // (kind, host, address) -> socket, for every bound socket. Each machine
    // has its own ports, loopback and Unix paths.
    bound: bound::Bound,
    listeners: BTreeMap<(Host, Addr), SimHandle>,
    next_port: BTreeMap<Host, u16>,
    // The ephemeral port range of each host with one of its own, and of
    // every other host when it is not Linux's default.
    ports: BTreeMap<Host, std::ops::RangeInclusive<u16>>,
    default_ports: Option<std::ops::RangeInclusive<u16>>,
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
    // The socket bound to each Unix socket file, by machine and inode: as
    // on Linux, a path finds a socket through its file, whatever the file
    // is named now.
    unix_nodes: BTreeMap<(Host, u64), SimHandle>,
    // The next abstract name a Unix autobind tries, per machine.
    next_unix_name: BTreeMap<Host, u32>,
    // The IPv6 sockets bound to `[::]` that take IPv4 traffic too.
    dual_stack: BTreeSet<SimHandle>,
    // The bound sockets whose port the system picked: clients, which a NAT
    // rebinding moves.
    picked_port: BTreeSet<SimHandle>,
    // The streams whose port a connect picked, with their host and address.
    // As on Linux, connections to different peers may share such a port;
    // `bound` holds one of them.
    connect_bound: BTreeMap<SimHandle, (Host, SocketAddr)>,
    // How many of those hold each (host, address).
    connect_addrs: BTreeMap<(Host, SocketAddr), usize>,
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
    // At most the earliest end of a TIME_WAIT entry, so that expiring them
    // walks the list only when one may have ended.
    time_wait_earliest: Duration,
    // How many TIME_WAIT entries hold each (host, port).
    time_wait_ports: BTreeMap<(Host, u16), usize>,
    // Sockets closed lately, the host they were on, and when the last
    // packet they sent arrives: a RST they answer with arrives no earlier.
    closed_in_flight: Vec<(SimHandle, Host, Duration)>,
    // The machines that are powered off: they answer nothing.
    pub(crate) down: BTreeSet<Host>,
    // A running hash of every datagram sent on the network, in order.
    datagram_digest: u64,
    // The latency of every link without a setting of its own, in place of
    // the configured one, and those of single links.
    latency: Option<crate::net::Latency>,
    link_latency: BTreeMap<(Host, Host), crate::net::Latency>,
    // The multicast groups each datagram socket joined.
    groups: BTreeMap<SimHandle, BTreeSet<IpAddr>>,
    pub(crate) faults: Faults,
    // The socket each waiting op waits on, and in `waiting_more` any other
    // (an op names one socket, so it stays empty): at least every socket
    // whose waiter lists hold the op, so that a cancel visits only those.
    waiting: HashMap<OpId, SimHandle, BuildHasherDefault<IdHasher>>,
    waiting_more: Vec<(OpId, SimHandle)>,
    // The readable message log, off unless asked for.
    log: log::Log,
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
    // The peer, and whether a connect picked the port: such a port is free
    // for a connect to another peer.
    peer: Option<Addr>,
    connect_bound: bool,
    // The peer's FIN arrived: the connection is in TIME_WAIT proper.
    fin_received: bool,
    until: Duration,
}

/// How long a connection closed first waits for the peer's FIN before it
/// lets its address go: Linux's `tcp_fin_timeout` default for an orphaned
/// FIN_WAIT_2.
const FIN_WAIT_TIMEOUT: Duration = Duration::from_secs(60);

/// A packet on its way through the network.
pub(crate) enum Packet {
    Syn {
        client: SimHandle,
        attempt: u64,
        from: Addr,
        to: Addr,
        to_host: Host,
        // The Unix socket a path led to, found through its file: it, not the
        // socket bound to its name now, takes the packet.
        target: Option<SimHandle>,
    },
    SynAck {
        client: SimHandle,
        attempt: u64,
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
        // As for `Syn`.
        target: Option<SimHandle>,
    },
}

/// A packet sent over a link between two hosts, on its way or held.
pub(crate) struct Flight {
    pub(crate) packet: Packet,
    link: (Host, Host),
    // When it was sent.
    sent: Duration,
    // Its place in the order packets were sent over links, which
    // `net::in_flight` reports as its id.
    id: u64,
}

/// The faults on the links between hosts. A link is one direction.
#[derive(Default)]
pub(crate) struct Faults {
    blocked: BTreeSet<(Host, Host)>,
    // The links `net::hold` holds, and the packets they hold, in the order
    // they were sent.
    holding: BTreeSet<(Host, Host)>,
    on_hold: Vec<Flight>,
    // The id of the last packet sent over a link.
    last_flight: u64,
    clogged: BTreeMap<(Host, Host), Duration>,
    latency: BTreeMap<(Host, Host), Duration>,
    // Stream packets a partition holds, in the order they were sent.
    held: Vec<Flight>,
    // When the last packet sent over a link arrives, and the earliest any
    // new one may: after the packets released by a heal.
    last: BTreeMap<(Host, Host), Duration>,
    floor: BTreeMap<(Host, Host), Duration>,
    pub(crate) udp_loss: Option<f64>,
    udp_duplicate: f64,
    udp_reorder: f64,
    pub(crate) cancelled_accept_lands: Option<f64>,
    // Random TCP connection failures: the setting of every link, in place
    // of the configured one, and those of single links.
    tcp_failure: Option<crate::net::TcpFailure>,
    tcp_failure_links: BTreeMap<(Host, Host), crate::net::TcpFailure>,
    // The links a failure broke, and when they are repaired.
    broken: BTreeMap<(Host, Host), Duration>,
}
