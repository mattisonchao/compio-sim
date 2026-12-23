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
use std::ffi::OsStr;
use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV6};
use std::os::unix::ffi::OsStrExt;
use std::path::PathBuf;
use std::task::Waker;
use std::time::Duration;

use compio::driver::sim::{OpId, SimHandle};
use socket2::SockAddr;

use super::tcp_info::{Counters, TcpState};
use super::{Host, bpf, errno};

mod arrive;
mod bind;
mod close;
mod connect;
mod crossing;
mod faults;
mod options;
mod packet;
mod socket;
mod table;
mod transfer;
mod unix;
mod waiters;

use self::waiters::Waiters;

pub(crate) use self::arrive::arrive;
pub(crate) use self::bind::bind;
pub(crate) use self::close::{close, forget, release_on_close, shutdown};
pub(crate) use self::connect::{
    accept, accept_nonblocking, cancel, connect, connect_nonblocking, connect_timed_out, listen,
    reset_aborted,
};
pub(crate) use self::faults::{
    add_latency, clog, heal, heal_all, partition, rebind_nat, reset, set_udp_faults,
};
pub(crate) use self::options::{attach_program, keepalive_due, set_option};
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
            // As Linux: the flow label is not part of the address, and a scope
            // only names the interface of a link-local one.
            None => {
                let scope = if a.ip().is_unicast_link_local() {
                    a.scope_id()
                } else {
                    0
                };
                SocketAddr::V6(SocketAddrV6::new(*a.ip(), a.port(), 0, scope))
            }
        },
        SocketAddr::V4(_) => addr,
    }
}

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
    // A non-blocking TCP connect failed and a call other than `connect`
    // reported it: as on Linux, the socket stays closed both ways
    // (`idle_shut`) until the next connect, which fails with `ECONNABORTED`.
    connect_aborted: bool,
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
    // The peer's machine, which packets to it go to, its socket gone or not.
    peer_host: Option<Host>,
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
    // Sockets closed lately, the host they were on, and when the last
    // packet they sent arrives: a RST they answer with arrives no earlier.
    closed_in_flight: Vec<(SimHandle, Host, Duration)>,
    // The machines that are powered off: they answer nothing.
    pub(crate) down: BTreeSet<Host>,
    // A running hash of every datagram sent on the network, in order.
    datagram_digest: u64,
    pub(crate) faults: Faults,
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
        // The client's machine, which the answer goes back to.
        from_host: Host,
    },
    SynAck {
        client: SimHandle,
        // The client's machine, even once its socket is gone.
        client_host: Host,
        // The server's machine.
        server_host: Host,
        attempt: u64,
        result: io::Result<SimHandle>,
    },
    // `to_host`: the receiver's machine, its socket gone or not.
    Data {
        from: SimHandle,
        // The sender's machine, which an RST in answer goes back to, its
        // socket gone or not.
        from_host: Host,
        to: SimHandle,
        to_host: Host,
        data: Vec<u8>,
    },
    Fin {
        to: SimHandle,
        to_host: Host,
        closed: bool,
    },
    Rst {
        to: SimHandle,
        to_host: Host,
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
