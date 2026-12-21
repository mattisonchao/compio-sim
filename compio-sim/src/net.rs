//! The simulated network (`--cfg compio_sim` only).
//!
//! compio's sockets talk to an in-memory network: TCP and Unix streams and
//! UDP datagrams between the sockets of the simulation, each packet delayed
//! by a random latency drawn from the seed.
//!
//! The functions here also inject network faults between [`Group`]s of
//! machines. A fault acts on packets as they are sent; packets already on
//! their way arrive as planned. [`hold`] keeps messages until [`release`],
//! and [`in_flight`] shows what is on the network.
//!
//! ```no_run
//! use std::time::Duration;
//!
//! use compio_sim::{machine, net};
//!
//! # compio_sim::Builder::new().build().unwrap().block_on(async {
//! let dc = machine::add_datacenter();
//! let (a, b, c) = (machine::add("a", dc), machine::add("b", dc), machine::add("c", dc));
//! // Cut `a` off from `b` and `c`; TCP data waits, datagrams are lost.
//! net::partition(a, [b, c]);
//! compio::time::sleep(Duration::from_secs(5)).await;
//! net::heal_all();
//! # }).unwrap();
//! ```
//!
//! # Message log
//!
//! Set `COMPIO_SIM_NET_LOG=1` to print one line to stderr for each thing
//! the network does with a TCP segment or UDP datagram: `send`, `hold` (by
//! a partition or [`hold`]), `release`, `duplicate`, `drop` (with the
//! reason: partition, loss, a TCP failure, reset, a closed socket, an
//! unreachable port, ...), `deliver` to the destination's network stack,
//! and `receive` when a program reads it. Each line has the virtual time,
//! the message's id as [`in_flight`] reports it (`#-` for a segment that a
//! TCP failure breaks as it leaves, before it has one), the protocol and
//! kind, its payload length, and the machine and address at each end.
//! Unix sockets are not logged.
//!
//! The log only reads the network: a run draws, schedules and traces the
//! same with it on or off. Replay a failing seed with it to see the
//! messages that led to the failure, in virtual-time order:
//!
//! ```sh
//! COMPIO_SIM_NET_LOG=1 just sim-replay 17 my_test
//! ```
//!
//! ```text
//! compio-sim net 0.001000000s send      #1 tcp syn 0 bytes, client 10.1.1.1:32768 -> server 10.1.2.1:80
//! compio-sim net 0.001734512s deliver   #1 tcp syn 0 bytes, client 10.1.1.1:32768 -> server 10.1.2.1:80
//! compio-sim net 0.004211003s drop      #5 udp datagram 3 bytes, client 10.1.1.1:32769 -> server 10.1.2.1:53 (partition)
//! compio-sim net 0.006032999s receive   tcp 5 bytes, server 10.1.2.1:80 <- 10.1.1.1:32768
//! ```

use std::collections::BTreeSet;
use std::net::IpAddr;
use std::time::Duration;

use crate::context;
use crate::machine::{Datacenter, Machine};
use crate::world::{Host, State, net as world};

mod in_flight;
mod latency;
mod settings;
mod tcp_failure;

pub use self::in_flight::{InFlight, MessageId, Protocol};
pub use self::latency::{Latency, LatencyDistribution, set_latency, set_latency_between};
pub(crate) use self::settings::check_ports;
pub use self::settings::{established, set_ephemeral_ports};
pub use self::tcp_failure::{TcpFailure, set_tcp_failure, set_tcp_failure_between};

/// Registers `ip` as an address of the host `name` for name resolution, as an
/// entry in `/etc/hosts` would. `localhost` resolves to `127.0.0.1` unless
/// registered.
///
/// # Panics
///
/// Panics when called outside a simulation.
pub fn add_host(name: &str, ip: IpAddr) {
    with(|st| st.net.add_host(name, ip));
}

/// Removes every address registered for the host `name`, by [`add_host`] or
/// for a machine, so that it no longer resolves. To point a name elsewhere,
/// remove it and add the new address. Removing `localhost` makes it resolve
/// to `127.0.0.1` again.
///
/// # Panics
///
/// Panics when called outside a simulation.
pub fn remove_host(name: &str) {
    with(|st| st.net.remove_host(name));
}

/// A set of machines that network faults apply to: machines, whole
/// datacenters, and the code outside any process.
///
/// Converts from a [`Machine`], a [`Datacenter`], and arrays, slices and
/// vectors of machines.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Group {
    machines: BTreeSet<Machine>,
    datacenters: BTreeSet<Datacenter>,
    outside: bool,
    all: bool,
}

impl Group {
    /// The code outside any process: the test body and the workloads that
    /// run on it.
    #[must_use]
    pub fn outside() -> Self {
        Self {
            outside: true,
            ..Self::default()
        }
    }

    /// Every machine, those added later included, and the code outside any
    /// process.
    #[must_use]
    pub fn all() -> Self {
        Self {
            outside: true,
            all: true,
            ..Self::default()
        }
    }

    /// This group and `other`.
    #[must_use]
    pub fn and(mut self, other: impl Into<Group>) -> Self {
        let other = other.into();
        self.machines.extend(other.machines);
        self.datacenters.extend(other.datacenters);
        self.outside |= other.outside;
        self.all |= other.all;
        self
    }

    fn hosts(&self) -> BTreeSet<Host> {
        context::with(|shared| {
            let mut machines = self.machines.clone();
            for dc in &self.datacenters {
                machines.extend(shared.cluster.borrow().machines_of(*dc));
            }
            let mut hosts: BTreeSet<Host> = machines.into_iter().map(Host::of).collect();
            if self.all {
                shared
                    .world()
                    .with_state(|st| hosts.extend(st.net.machine_hosts()));
            }
            if self.outside {
                hosts.insert(Host::ROOT);
            }
            hosts
        })
    }
}

impl From<Machine> for Group {
    fn from(machine: Machine) -> Self {
        Self {
            machines: [machine].into(),
            ..Self::default()
        }
    }
}

impl From<Datacenter> for Group {
    fn from(datacenter: Datacenter) -> Self {
        Self {
            datacenters: [datacenter].into(),
            ..Self::default()
        }
    }
}

impl From<&[Machine]> for Group {
    fn from(machines: &[Machine]) -> Self {
        Self {
            machines: machines.iter().copied().collect(),
            ..Self::default()
        }
    }
}

impl From<Vec<Machine>> for Group {
    fn from(machines: Vec<Machine>) -> Self {
        machines.as_slice().into()
    }
}

impl<const N: usize> From<[Machine; N]> for Group {
    fn from(machines: [Machine; N]) -> Self {
        machines.as_slice().into()
    }
}

fn with<T>(f: impl FnOnce(&mut State) -> T) -> T {
    context::with(|shared| shared.world().with_state(f))
}

/// Cuts the network between `a` and `b`, both ways.
///
/// TCP packets wait, as retransmissions would, and arrive in order once
/// the partition [heals](heal); a connect waits too. Datagrams are lost.
/// Machines within `a`, or within `b`, still reach each other.
///
/// # Panics
///
/// Panics when called outside a simulation.
pub fn partition(a: impl Into<Group>, b: impl Into<Group>) {
    let (a, b) = (a.into().hosts(), b.into().hosts());
    with(|st| world::partition(st, &a, &b, true));
}

/// Cuts the network from `from` to `to` only: `to` still reaches `from`.
///
/// # Panics
///
/// Panics when called outside a simulation.
pub fn partition_oneway(from: impl Into<Group>, to: impl Into<Group>) {
    let (from, to) = (from.into().hosts(), to.into().hosts());
    with(|st| world::partition(st, &from, &to, false));
}

/// Restores the network between `a` and `b`, both ways. What the partition
/// held is sent, in order.
///
/// # Panics
///
/// Panics when called outside a simulation.
pub fn heal(a: impl Into<Group>, b: impl Into<Group>) {
    let (a, b) = (a.into().hosts(), b.into().hosts());
    with(|st| world::heal(st, &a, &b));
}

/// Removes every network fault: partitions heal, holds are released, clogs
/// and extra latency end, datagrams are no longer duplicated or reordered, and lost only as
/// [`Builder::udp_loss`](crate::Builder::udp_loss) set, and cancelled
/// accepts take connections only as
/// [`Builder::cancelled_accept_lands`](crate::Builder::cancelled_accept_lands)
/// set, broken links are repaired, and TCP connections break only as
/// [`Builder::tcp_failure`](crate::Builder::tcp_failure)
/// set.
///
/// # Panics
///
/// Panics when called outside a simulation.
pub fn heal_all() {
    with(world::heal_all);
}

/// Holds every message sent between `a` and `b`, both ways, from now on:
/// TCP segments and UDP datagrams (and so QUIC) are queued until
/// [`release`] instead of delivered. A connect waits too.
///
/// Messages already on their way when the hold starts arrive as planned,
/// as with [`clog`]. Machines within `a`, or within `b`, still reach each
/// other, and so do sockets on one machine. [`in_flight`] lists what the
/// hold keeps, and [`drop_held`] loses one of its datagrams.
///
/// A hold composes with the other faults:
/// - A datagram is lost, or not, as it is sent; a held one has survived.
/// - A [`partition`] of the link comes first: what it holds or drops is
///   not held. A link still partitioned at release keeps the released TCP
///   segments until it heals, and drops the released datagrams.
/// - [`heal`] ends partitions only; [`heal_all`] also releases every hold.
/// - [`reset`] fails the connections at once; their held segments are
///   discarded when they arrive.
/// - A process that is killed closes its sockets as usual, and its FIN or
///   RST is held behind what it sent, as its kernel would send them.
/// - A machine that loses power ([`machine::kill`](crate::machine::kill),
///   [`machine::reboot`](crate::machine::reboot) or attrition) loses what
///   the holds keep from it: nothing is left to retransmit its segments.
///   What is held on its way to it is delivered on release, as to any
///   machine that is down.
///
/// ```no_run
/// use compio::net::UdpSocket;
/// use compio_sim::{machine, net};
///
/// # compio_sim::Builder::new().build().unwrap().block_on(async {
/// let dc = machine::add_datacenter();
/// let server = machine::add("server", dc);
/// let socket = UdpSocket::bind("0.0.0.0:0").await.unwrap();
/// net::hold(net::Group::outside(), server);
/// socket.send_to(b"ping".to_vec(), (server.ip(), 53)).await.unwrap();
/// let held = net::in_flight(net::Group::outside(), server);
/// assert!(held.len() == 1 && held[0].held && held[0].len == 4);
/// // The server sees nothing until the release.
/// net::release(net::Group::outside(), server);
/// # }).unwrap();
/// ```
///
/// # Panics
///
/// Panics when called outside a simulation.
pub fn hold(a: impl Into<Group>, b: impl Into<Group>) {
    let (a, b) = (a.into().hosts(), b.into().hosts());
    with(|st| world::hold(st, &a, &b, true));
}

/// Holds what is sent from `from` to `to` only, as [`hold`] does: `to`
/// still reaches `from`. [`release`] ends it.
///
/// # Panics
///
/// Panics when called outside a simulation.
pub fn hold_oneway(from: impl Into<Group>, to: impl Into<Group>) {
    let (from, to) = (from.into().hosts(), to.into().hosts());
    with(|st| world::hold(st, &from, &to, false));
}

/// Ends the holds between `a` and `b`, both ways, and sends what they kept.
///
/// Each held message leaves now, in the order the messages were sent, with
/// a latency drawn from the seed as for a message sent now (plus any
/// [`add_latency`] or [`clog`] of its link). It arrives after whatever is
/// already on its way over its link, so a stream's bytes stay in order.
/// Released datagrams are neither duplicated nor reordered. Releasing links
/// that are not held does nothing.
///
/// # Panics
///
/// Panics when called outside a simulation.
pub fn release(a: impl Into<Group>, b: impl Into<Group>) {
    let (a, b) = (a.into().hosts(), b.into().hosts());
    with(|st| world::release_hold(st, &a, &b));
}

/// The messages sent between `a` and `b`, either way, that have not
/// arrived yet: those on their way and those a [`hold`] or a [`partition`]
/// keeps, in the order they were sent. Reading them changes nothing.
///
/// Messages within one machine, Unix sockets' included, never wait on the
/// network and are not listed.
///
/// # Panics
///
/// Panics when called outside a simulation.
#[must_use]
pub fn in_flight(a: impl Into<Group>, b: impl Into<Group>) -> Vec<InFlight> {
    let (a, b) = (a.into().hosts(), b.into().hosts());
    with(|st| world::in_flight(st, &a, &b))
}

/// Loses the UDP datagram `id` that a [`hold`] keeps, as if the network
/// dropped it. Returns whether there was such a datagram.
///
/// A TCP segment can't be dropped, and `false` is returned: TCP would send
/// it again, so a lost segment would only delay the stream. To fail a
/// connection, [`reset`] it.
///
/// # Panics
///
/// Panics when called outside a simulation.
#[must_use]
pub fn drop_held(id: MessageId) -> bool {
    with(|st| world::drop_held(st, id))
}

/// Holds what is sent between `a` and `b`, both ways, for `duration`: it
/// arrives once the clog is over, in order.
///
/// # Panics
///
/// Panics when called outside a simulation.
pub fn clog(a: impl Into<Group>, b: impl Into<Group>, duration: Duration) {
    let (a, b) = (a.into().hosts(), b.into().hosts());
    let until = crate::time::elapsed() + duration;
    with(|st| world::clog(st, &a, &b, until));
}

/// Adds `extra` latency to every packet between `a` and `b`, both ways,
/// until [`heal_all`]. Zero removes it.
///
/// # Panics
///
/// Panics when called outside a simulation.
pub fn add_latency(a: impl Into<Group>, b: impl Into<Group>, extra: Duration) {
    let (a, b) = (a.into().hosts(), b.into().hosts());
    with(|st| world::add_latency(st, &a, &b, extra));
}

/// Resets every TCP connection between `a` and `b`: both ends fail their
/// next read with `ECONNRESET`, and the bytes they had not read are lost.
///
/// # Panics
///
/// Panics when called outside a simulation.
pub fn reset(a: impl Into<Group>, b: impl Into<Group>) {
    let (a, b) = (a.into().hosts(), b.into().hosts());
    with(|st| world::reset(st, &a, &b));
}

/// Loses each UDP datagram with probability `p` from now on, in place of
/// [`Builder::udp_loss`](crate::Builder::udp_loss) until [`heal_all`].
///
/// # Panics
///
/// Panics when called outside a simulation.
pub fn set_udp_loss(p: f64) {
    with(|st| st.net.faults.udp_loss = Some(p));
}

/// Makes a cancelled accept take and close a queued connection with
/// probability `p` from now on, in place of
/// [`Builder::cancelled_accept_lands`](crate::Builder::cancelled_accept_lands)
/// until [`heal_all`].
///
/// # Panics
///
/// Panics when called outside a simulation.
pub fn set_cancelled_accept_lands(p: f64) {
    with(|st| st.net.faults.cancelled_accept_lands = Some(p));
}

/// Sends each UDP datagram twice with probability `p`, the copy with a
/// latency of its own, until [`heal_all`].
///
/// # Panics
///
/// Panics when called outside a simulation.
pub fn set_udp_duplication(p: f64) {
    with(|st| world::set_udp_faults(st, Some(p), None));
}

/// Lets each UDP datagram, with probability `p`, keep the latency it drew
/// instead of arriving after the datagrams its socket sent before, so that
/// datagrams overtake each other, until [`heal_all`].
///
/// # Panics
///
/// Panics when called outside a simulation.
pub fn set_udp_reordering(p: f64) {
    with(|st| world::set_udp_faults(st, None, Some(p)));
}

/// How a NAT rebinding changes the address a UDP flow comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Rebinding {
    /// A new port on the same address, as when a NAT mapping times out and
    /// the next datagram opens a new one.
    Port,
    /// A new address and port, as when a carrier-grade NAT moves the flow
    /// to another of its addresses. The address comes from `100.64.0.0/10`
    /// (or `fd00:0:0:0:ffff::/80` for IPv6).
    Address,
}

/// Rebinds the NAT in front of `group`: from now on, every UDP socket of its
/// machines whose port the system picked, as a client's is (bound to port 0,
/// or not bound before it sent), sends what leaves the machine from a new port (and with
/// [`Rebinding::Address`], a new address), drawn from the seed. Peers see
/// the flow come from the new address mid-connection, as a QUIC server sees
/// a client's NAT rebind.
///
/// Datagrams to the new address reach the socket. Datagrams to the address
/// it had before are lost, as are datagrams from other machines to the
/// socket's own address. The socket's own name (`getsockname`) does not
/// change, and loopback traffic is not translated. Sockets bound to a port
/// of their own choosing, as servers are, keep their address, as behind a
/// port forward. [`heal_all`] does not
/// undo a rebinding; rebind again to move the flow once more.
///
/// # Panics
///
/// Panics when called outside a simulation.
pub fn rebind_nat(group: impl Into<Group>, how: Rebinding) {
    let hosts = group.into().hosts();
    with(|st| world::rebind_nat(st, &hosts, how == Rebinding::Address));
}
