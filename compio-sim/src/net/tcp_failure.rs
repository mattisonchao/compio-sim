//! Random TCP connection failures, and the time a broken link takes to
//! repair.

use std::time::Duration;

use super::{Group, with};
use crate::world::net as world;

/// How often TCP connections between machines break at random, and how
/// long their link then stays broken.
///
/// Each TCP segment sent between two machines (data, or the SYN that opens
/// a connection) breaks with probability [`rate`](Self::rate), drawn from
/// the seed as it is sent:
/// - A data segment is lost and its connection fails at both ends at once,
///   as [`reset`](super::reset) fails it: each end's next read or write
///   fails with `ECONNRESET`, the bytes it had not read are lost, and later
///   reads return end of file while writes fail with `EPIPE`, as on Linux.
/// - A SYN is refused: the connect fails with `ECONNREFUSED`, a network
///   delay later.
///
/// The link between the two machines is then broken, both ways, for a
/// time drawn from [`repair`](Self::repair): every connect across it is
/// refused, and every data segment on it fails its connection, without
/// another draw. Once repaired, new connections succeed again (each
/// segment still breaks at the rate). Zero repair time, the default, lets
/// the next connection through at once.
///
/// Loopback traffic, sockets on one machine, Unix sockets and UDP never
/// break. Segments already on their way, or kept by a
/// [`hold`](super::hold) or a [`partition`](super::partition), arrive as
/// planned. A rate of zero, the default, draws nothing, so seeds replay as
/// they do without it.
///
/// ```no_run
/// use std::time::Duration;
///
/// use compio_sim::net::{self, TcpFailure};
///
/// # compio_sim::Builder::new().build().unwrap().block_on(async {
/// // One segment in a thousand breaks its connection, and its link then
/// // refuses connections for up to a second.
/// net::set_tcp_failure(
///     TcpFailure::new()
///         .rate(0.001)
///         .repair(Duration::ZERO, Duration::from_secs(1)),
/// );
/// # }).unwrap();
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Default)]
#[non_exhaustive]
pub struct TcpFailure {
    /// The probability that a TCP segment breaks its connection.
    pub rate: f64,
    /// The range the time a broken link stays broken is drawn from.
    pub repair: (Duration, Duration),
}

impl TcpFailure {
    /// No failures: rate zero, and no repair time.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Sets the probability that a TCP segment breaks its connection.
    ///
    /// # Panics
    ///
    /// Panics if `p` is not between 0 and 1.
    #[must_use]
    pub fn rate(mut self, p: f64) -> Self {
        assert!(
            (0.0..=1.0).contains(&p),
            "compio-sim: a TCP failure rate must be between 0 and 1, not {p}"
        );
        self.rate = p;
        self
    }

    /// Sets the range the time a broken link stays broken is drawn from.
    ///
    /// # Panics
    ///
    /// Panics if `min` is greater than `max`.
    #[must_use]
    pub fn repair(mut self, min: Duration, max: Duration) -> Self {
        assert!(
            min <= max,
            "compio-sim: TCP repair min {min:?} is greater than max {max:?}"
        );
        self.repair = (min, max);
        self
    }
}

/// Breaks TCP connections between machines as `failure` says, from now on,
/// in place of [`Builder::tcp_failure`](crate::Builder::tcp_failure) until
/// [`heal_all`](super::heal_all). Links set with
/// [`set_tcp_failure_between`] keep their own.
///
/// # Panics
///
/// Panics when called outside a simulation.
pub fn set_tcp_failure(failure: TcpFailure) {
    with(|st| world::set_tcp_failure(st, failure));
}

/// Breaks TCP connections between `a` and `b`, both ways, as `failure`
/// says, from now on, in place of the global setting until
/// [`heal_all`](super::heal_all). [`TcpFailure::new`] turns failures off on
/// those links.
///
/// ```no_run
/// use compio_sim::machine;
/// use compio_sim::net::{self, Group, TcpFailure};
///
/// # compio_sim::Builder::new().build().unwrap().block_on(async {
/// let dc = machine::add_datacenter();
/// let flaky = machine::add("flaky", dc);
/// // Every connection between the tests and `flaky` breaks at its first
/// // data segment.
/// net::set_tcp_failure_between(Group::outside(), flaky, TcpFailure::new().rate(1.0));
/// # }).unwrap();
/// ```
///
/// # Panics
///
/// Panics when called outside a simulation.
pub fn set_tcp_failure_between(a: impl Into<Group>, b: impl Into<Group>, failure: TcpFailure) {
    let (a, b) = (a.into().hosts(), b.into().hosts());
    with(|st| world::set_tcp_failure_between(st, &a, &b, failure));
}
