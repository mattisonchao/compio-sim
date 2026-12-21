//! What [`in_flight`](super::in_flight) reports about a message on the
//! network.

use std::net::SocketAddr;
use std::time::Duration;

use crate::machine::Machine;

/// The id of a message on the simulated network, unique within a
/// simulation. Ids grow in the order messages are sent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct MessageId(pub(crate) u64);

/// The protocol of a message on the simulated network.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Protocol {
    /// A TCP segment: data, or a SYN, FIN or RST with no payload.
    Tcp,
    /// A UDP datagram (QUIC travels in these).
    Udp,
}

/// A message sent between two machines that has not arrived yet: on its
/// way, or held by [`hold`](super::hold) or a
/// [`partition`](super::partition).
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct InFlight {
    /// The message's id, for [`drop_held`](super::drop_held).
    pub id: MessageId,
    /// Whether it is a TCP segment or a UDP datagram.
    pub protocol: Protocol,
    /// The machine it was sent from; `None` for the code outside any
    /// process.
    pub from: Option<Machine>,
    /// The machine it is for; `None` for the code outside any process.
    pub to: Option<Machine>,
    /// The address it was sent from, when its socket still knows it.
    pub source: Option<SocketAddr>,
    /// The address it is for, when its socket still knows it.
    pub destination: Option<SocketAddr>,
    /// The bytes of payload it carries: zero for a SYN, FIN or RST.
    pub len: usize,
    /// When it was sent, as [`time::elapsed`](crate::time::elapsed) read
    /// then.
    pub sent: Duration,
    /// Whether a hold or a partition keeps it; `false` while it is on its
    /// way.
    pub held: bool,
}
