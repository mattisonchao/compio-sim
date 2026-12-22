//! Control messages: the traffic class a datagram is sent with, and the
//! control messages a received datagram comes with.

use std::collections::BTreeMap;
use std::net::IpAddr;

use super::{Addr, Received, Socket};
use crate::world::cmsg;

impl Socket {
    /// The traffic class (TOS) byte of a datagram sent with `control`: an
    /// `IP_TOS` or `IPV6_TCLASS` control message, else the socket option.
    pub(super) fn send_tos(&self, control: &[u8]) -> u8 {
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
pub(super) fn recv_control(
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
