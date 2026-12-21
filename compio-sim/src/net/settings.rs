//! Settings of the machines' network stacks, and what they hold.

use std::ops::RangeInclusive;

use super::{Group, with};
use crate::world::net as world;

/// Makes the machines of `group` pick ephemeral ports from `ports` from now
/// on, as Linux's `net.ipv4.ip_local_port_range` does, in place of
/// [`Builder::ephemeral_ports`](crate::Builder::ephemeral_ports). A
/// socket that binds to port 0, or connects without binding, takes one;
/// sockets that hold a port keep it.
///
/// With every port of the range taken, a bind to port 0 fails with
/// [`AddrInUse`](std::io::ErrorKind::AddrInUse), and a connect with
/// [`AddrNotAvailable`](std::io::ErrorKind::AddrNotAvailable), as on Linux.
/// A narrow range makes that easy to test:
///
/// ```no_run
/// use compio::net::UdpSocket;
/// use compio_sim::net::{self, Group};
///
/// # compio_sim::Builder::new().build().unwrap().block_on(async {
/// net::set_ephemeral_ports(Group::outside(), 40000..=40001);
/// let _a = UdpSocket::bind("0.0.0.0:0").await.unwrap();
/// let _b = UdpSocket::bind("0.0.0.0:0").await.unwrap();
/// let err = UdpSocket::bind("0.0.0.0:0").await.unwrap_err();
/// assert_eq!(err.kind(), std::io::ErrorKind::AddrInUse);
/// # }).unwrap();
/// ```
///
/// # Panics
///
/// Panics when called outside a simulation, or if `ports` is empty or
/// starts at port 0.
pub fn set_ephemeral_ports(group: impl Into<Group>, ports: RangeInclusive<u16>) {
    check_ports(&ports);
    let hosts = group.into().hosts();
    with(|st| world::set_ephemeral_ports(st, &hosts, &ports));
}

/// Checks that `ports` can be an ephemeral port range.
pub(crate) fn check_ports(ports: &RangeInclusive<u16>) {
    assert!(
        *ports.start() >= 1 && ports.start() <= ports.end(),
        "compio-sim: an ephemeral port range must be a non-empty range of \
         ports from 1, not {ports:?}"
    );
}

/// The number of TCP sockets on the machines of `group` whose connection
/// is established, as `ss -t state established` would count them on each
/// machine. Accepted connections count once their handshake is done, even
/// before an accept takes them; a connection whose ends are both in
/// `group` counts twice, once for each end. Connections that are closing,
/// reset or timed out do not count, nor do Unix sockets.
///
/// ```no_run
/// use compio::net::{TcpListener, TcpStream};
/// use compio_sim::net::{self, Group};
///
/// # compio_sim::Builder::new().build().unwrap().block_on(async {
/// let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
/// let _client = TcpStream::connect(listener.local_addr().unwrap()).await.unwrap();
/// let (_server, _) = listener.accept().await.unwrap();
/// assert_eq!(net::established(Group::outside()), 2);
/// # }).unwrap();
/// ```
///
/// # Panics
///
/// Panics when called outside a simulation.
#[must_use]
pub fn established(group: impl Into<Group>) -> usize {
    let hosts = group.into().hosts();
    with(|st| world::established(st, &hosts))
}
