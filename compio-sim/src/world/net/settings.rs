//! Settings of the network stacks: ephemeral port ranges and default
//! buffer sizes, and the count of established TCP connections.

use std::collections::BTreeSet;
use std::ops::RangeInclusive;

use super::{EPHEMERAL_PORTS, Net, Socket, SocketState};
use crate::world::tcp_info::TcpState;
use crate::world::{Host, Object, State};

/// The default sizes of the send and receive buffers of TCP and UDP
/// sockets, as `getsockopt` reports them for a socket that never set them.
pub(crate) const DEFAULT_BUFFERS: (usize, usize) = (16384, 131_072);

impl Net {
    /// The ports `host` picks from for a socket that asks for any.
    pub(super) fn ephemeral_ports(&self, host: Host) -> RangeInclusive<u16> {
        self.ports
            .get(&host)
            .or(self.default_ports.as_ref())
            .cloned()
            .unwrap_or(EPHEMERAL_PORTS)
    }

    /// Makes `ports` the range every host picks from, unless it has one of
    /// its own.
    pub(crate) fn set_default_ports(&mut self, ports: RangeInclusive<u16>) {
        self.default_ports = (ports != EPHEMERAL_PORTS).then_some(ports);
    }
}

/// Make `ports` the range the machines of `hosts` pick ephemeral ports
/// from.
pub(crate) fn set_ephemeral_ports(
    st: &mut State,
    hosts: &BTreeSet<Host>,
    ports: &RangeInclusive<u16>,
) {
    for host in hosts {
        st.net.ports.insert(*host, ports.clone());
    }
}

/// The number of TCP sockets of `hosts` whose connection is established.
pub(crate) fn established(st: &State, hosts: &BTreeSet<Host>) -> usize {
    st.objects
        .values()
        .filter(|o| match o {
            Object::Socket(
                s @ Socket {
                    state: SocketState::Stream(stream),
                    ..
                },
            ) => {
                !s.is_unix()
                    && hosts.contains(&s.host)
                    && stream.tcp_state() == TcpState::Established
            }
            _ => false,
        })
        .count()
}

impl Socket {
    /// Give a new TCP or UDP socket the configured buffer sizes, when they
    /// are not Linux's defaults, as if it had set them.
    pub(crate) fn set_default_buffers(&mut self, tcp: (usize, usize), udp: (usize, usize)) {
        let sizes = match self.protocol {
            _ if self.is_unix() => return,
            libc::IPPROTO_TCP => tcp,
            libc::IPPROTO_UDP => udp,
            _ => return,
        };
        let (send, receive) = (sizes.0, sizes.1);
        for (name, size, default) in [
            (libc::SO_SNDBUF, send, DEFAULT_BUFFERS.0),
            (libc::SO_RCVBUF, receive, DEFAULT_BUFFERS.1),
        ] {
            if size != default {
                let size = i32::try_from(size).unwrap_or(i32::MAX);
                self.options
                    .insert((libc::SOL_SOCKET, name), size.to_ne_bytes().to_vec());
            }
        }
    }
}
