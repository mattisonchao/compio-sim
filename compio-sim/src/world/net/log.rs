//! A readable log of the messages on the simulated network, one line per
//! send, delivery, drop and read, for debugging a seed.
//!
//! The log is off unless [`ENV`] is set. It only reads the world: it draws
//! nothing and schedules nothing, so a run is the same with it on or off.
//! Unix socket packets, which never leave the kernel, are not logged.

use std::fmt;
use std::net::SocketAddr;
use std::time::Duration;

use compio::driver::sim::{RecvMeta, SimHandle};

use super::arrive::arrive;
use super::hold::{describe, describe_packet};
use super::{Addr, Flight, Net, Packet, SocketState};
use crate::machine::Machine;
use crate::net::{InFlight, Protocol};
use crate::world::{Host, State};

/// The environment variable that turns the log on: any value but empty or
/// `0`.
pub(crate) const ENV: &str = "COMPIO_SIM_NET_LOG";

/// Whether [`ENV`] turns the log on.
///
/// Read once per process: it is set when the test starts, and each read
/// scans the whole environment, which every simulation would pay for.
pub(crate) fn from_env() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os(ENV).is_some_and(|v| !v.is_empty() && v != "0"))
}

/// The state of the log.
#[derive(Default)]
pub(super) struct Log {
    on: bool,
    // The packet being delivered, as its line shows it, for the reason a
    // delivery drops it.
    arriving: Option<String>,
}

impl Net {
    /// An empty network, which logs its messages if `on`.
    pub(crate) fn with_log(on: bool) -> Self {
        let log = Log { on, arriving: None };
        Self {
            log,
            ..Self::default()
        }
    }
}

/// Why the network dropped or kept a packet.
#[derive(Debug, Clone, Copy)]
pub(super) enum Reason {
    /// Its link is partitioned: a datagram is dropped, a stream packet
    /// waits for the heal.
    Partition,
    /// Its link is held: it waits for the release.
    Hold,
    /// Random datagram loss.
    Loss,
    /// `net::drop_held` dropped it while a hold kept it.
    DropHeld,
    /// Its sender lost power while a hold kept it.
    PowerOff,
    /// It reached a connection that was reset.
    Reset,
    /// It reached a socket that was not connected yet.
    NotConnected,
    /// Its socket was closed.
    Closed,
    /// A NAT that was rebound no longer forwards its address.
    Nat,
    /// No socket is bound to its address.
    Unreachable,
    /// It reached a connected datagram socket from another address.
    NotFromPeer,
    /// No socket takes a multicast or broadcast datagram on its host.
    NoReceiver,
    /// A random TCP connection failure broke it as it left.
    TcpFailure,
    /// A SYN-ACK for a connect attempt that is over: it timed out or was
    /// aborted, or a later attempt took its place.
    StaleAttempt,
}

impl fmt::Display for Reason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Partition => "partition",
            Self::Hold => "hold",
            Self::Loss => "loss",
            Self::DropHeld => "dropped while held",
            Self::PowerOff => "sender powered off",
            Self::Reset => "reset",
            Self::NotConnected => "not connected",
            Self::Closed => "closed",
            Self::Nat => "NAT rebound",
            Self::Unreachable => "port unreachable",
            Self::NotFromPeer => "not from the connected peer",
            Self::TcpFailure => "tcp failure",
            Self::NoReceiver => "no receiver",
            Self::StaleAttempt => "connect attempt over",
        })
    }
}

/// `flight` was sent.
pub(super) fn sent(st: &State, flight: &Flight) {
    line(st, flight, "send", None);
}

/// `flight` is a copy of a datagram that the network duplicated.
pub(super) fn duplicated(st: &State, flight: &Flight) {
    line(st, flight, "duplicate", None);
}

/// A partition or a hold keeps `flight` until it ends.
pub(super) fn held(st: &State, flight: &Flight, why: Reason) {
    line(st, flight, "hold", Some(why));
}

/// A partition healed, or a hold was released, and `flight` goes on.
pub(super) fn released(st: &State, flight: &Flight) {
    line(st, flight, "release", None);
}

/// The network dropped `flight` before it arrived.
pub(super) fn dropped(st: &State, flight: &Flight, why: Reason) {
    line(st, flight, "drop", Some(why));
}

/// `packet`, a TCP segment about to go over `link`, broke its connection
/// and is lost before it was given an id.
pub(super) fn broken(st: &State, link: (Host, Host), packet: &Packet) {
    if st.net.log.on {
        let shown = show(st, &describe_packet(st, packet, link), packet);
        print(st.now, "drop", &shown, Some(Reason::TcpFailure));
    }
}

/// `flight` reaches its destination's network stack, which takes it.
pub(crate) fn deliver(st: &mut State, flight: Flight) {
    if st.net.log.on {
        let shown = show(st, &describe(st, &flight, false), &flight.packet);
        print(st.now, "deliver", &shown, None);
        st.net.log.arriving = Some(shown);
    }
    arrive(st, flight.packet);
    st.net.log.arriving = None;
}

/// The packet being delivered is dropped on arrival.
pub(super) fn dropped_on_arrival(st: &State, why: Reason) {
    if let Some(shown) = &st.net.log.arriving {
        print(st.now, "drop", shown, Some(why));
    }
}

/// The program read from socket `h`, as `meta` says.
pub(super) fn received(st: &State, h: SimHandle, meta: &RecvMeta) {
    if !st.net.log.on {
        return;
    }
    let Ok(socket) = st.socket(h) else { return };
    let (protocol, from) = match &socket.state {
        // A stream read of nothing is its end, not a message.
        SocketState::Stream(_) if meta.len == 0 => return,
        // Neither is a datagram read with no source: the end a socket shut
        // down for reading gives a receive that would wait.
        SocketState::Dgram(_) if meta.addr.is_none() => return,
        SocketState::Stream(_) => ("tcp", inet(socket.peer.as_ref())),
        _ => ("udp", meta.addr.as_ref().and_then(|a| a.as_socket())),
    };
    if socket.is_unix() {
        return;
    }
    let shown = format!(
        "{protocol} {} bytes, {} <- {}",
        meta.len,
        end(st, socket.host.machine(), inet(socket.local.as_ref())),
        address(from),
    );
    print(st.now, "receive", &shown, None);
}

fn line(st: &State, flight: &Flight, what: &str, why: Option<Reason>) {
    if st.net.log.on {
        let shown = show(st, &describe(st, flight, false), &flight.packet);
        print(st.now, what, &shown, why);
    }
}

fn print(now: Duration, what: &str, shown: &str, why: Option<Reason>) {
    let secs = now.as_secs();
    let nanos = now.subsec_nanos();
    match why {
        Some(why) => eprintln!("compio-sim net {secs}.{nanos:09}s {what:<9} {shown} ({why})"),
        None => eprintln!("compio-sim net {secs}.{nanos:09}s {what:<9} {shown}"),
    }
}

/// A packet as a line shows it: `#7 tcp data 5 bytes, client 10.1.1.1:32768
/// -> server 10.1.2.1:80`.
fn show(st: &State, message: &InFlight, packet: &Packet) -> String {
    let kind = match packet {
        Packet::Syn { .. } => "syn",
        Packet::SynAck { .. } => "syn-ack",
        Packet::Data { .. } => "data",
        Packet::Fin { .. } => "fin",
        Packet::Rst { .. } => "rst",
        Packet::Datagram { .. } => "datagram",
    };
    let protocol = match message.protocol {
        Protocol::Udp => "udp",
        _ => "tcp",
    };
    format!(
        "#{} {protocol} {kind} {} bytes, {} -> {}",
        // Ids start at 1; a packet lost before it got one has 0.
        match message.id.0 {
            0 => "-".to_owned(),
            id => id.to_string(),
        },
        message.len,
        end(st, message.from, message.source),
        end(st, message.to, message.destination),
    )
}

/// A machine and an address on it.
fn end(st: &State, machine: Option<Machine>, addr: Option<SocketAddr>) -> String {
    let name = match machine {
        Some(m) => st.shared.cluster.borrow().machine(m).name.clone(),
        None => "outside".to_owned(),
    };
    format!("{name} {}", address(addr))
}

fn address(addr: Option<SocketAddr>) -> String {
    addr.map_or_else(|| "?".to_owned(), |a| a.to_string())
}

fn inet(addr: Option<&Addr>) -> Option<SocketAddr> {
    match addr {
        Some(Addr::Inet(a)) => Some(*a),
        _ => None,
    }
}
