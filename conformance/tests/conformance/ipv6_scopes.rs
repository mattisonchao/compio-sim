//! IPv6 flow information and scope ids: neither is part of an address,
//! and a scope only names the interface of a link-local one.

use std::mem::MaybeUninit;
use std::net::{Ipv6Addr, SocketAddr, SocketAddrV6};
use std::time::Duration;

use compio::time::sleep;
use compio_sim_conformance::conformance;
use socket2::{Domain, SockAddr, Socket, Type};

fn v6(ip: Ipv6Addr, port: u16, flow: u32, scope: u32) -> SockAddr {
    SockAddr::from(SocketAddrV6::new(ip, port, flow, scope))
}

/// The flow information and scope id of a name.
fn flow_scope(a: std::io::Result<SockAddr>) -> (u32, u32) {
    match a.unwrap().as_socket() {
        Some(SocketAddr::V6(a)) => (a.flowinfo(), a.scope_id()),
        other => panic!("not IPv6: {other:?}"),
    }
}

fn errno<T>(r: std::io::Result<T>) -> Option<i32> {
    r.err().and_then(|e| e.raw_os_error())
}

fn link_local() -> Ipv6Addr {
    "fe80::1".parse().unwrap()
}

conformance! {
    /// Pins: a bind, connect or send to ::1 with a flow label or a scope id works as without them, and every name drops both: a listener bound with a flow label takes a plain connect, a connect with a flow label or scope reaches it, a datagram sent with a scope arrives, and getsockname, getpeername, accept and recvfrom name the address with flow 0 and scope 0.
    async fn flow_info_and_scope_ids_are_not_part_of_an_address() {
        let lo = Ipv6Addr::LOCALHOST;
        let l = Socket::new(Domain::IPV6, Type::STREAM, None).unwrap();
        l.bind(&v6(lo, 0, 0x12345, 7)).unwrap();
        l.listen(8).unwrap();
        l.set_nonblocking(true).unwrap();
        assert_eq!(flow_scope(l.local_addr()), (0, 0));
        let port = l.local_addr().unwrap().as_socket().unwrap().port();
        for (flow, scope) in [(0, 0), (0x54321, 0), (0, 1), (0, 99)] {
            let c = Socket::new(Domain::IPV6, Type::STREAM, None).unwrap();
            c.connect(&v6(lo, port, flow, scope)).unwrap();
            assert_eq!(flow_scope(c.peer_addr()), (0, 0), "flow {flow} scope {scope}");
            sleep(Duration::from_millis(20)).await;
            let (_, peer) = l.accept().unwrap();
            assert_eq!(flow_scope(Ok(peer)), (0, 0));
        }
        let a = Socket::new(Domain::IPV6, Type::DGRAM, None).unwrap();
        a.bind(&v6(lo, 0, 0, 0)).unwrap();
        a.set_nonblocking(true).unwrap();
        let ap = a.local_addr().unwrap().as_socket().unwrap().port();
        let b = Socket::new(Domain::IPV6, Type::DGRAM, None).unwrap();
        b.bind(&v6(lo, 0, 0, 99)).unwrap();
        assert_eq!(flow_scope(b.local_addr()), (0, 0));
        b.send_to(b"x", &v6(lo, ap, 0x777, 99)).unwrap();
        sleep(Duration::from_millis(20)).await;
        let mut buf = [MaybeUninit::uninit(); 4];
        let (n, from) = a.recv_from(&mut buf).unwrap();
        assert_eq!((n, flow_scope(Ok(from))), (1, (0, 0)));
        let c = Socket::new(Domain::IPV6, Type::DGRAM, None).unwrap();
        c.connect(&v6(lo, ap, 0x777, 5)).unwrap();
        assert_eq!(flow_scope(c.peer_addr()), (0, 0));
    }

    /// Pins: no address of this host is link-local. Binding fe80::1 fails with EINVAL without a scope, EADDRNOTAVAIL on the loopback interface (index 1), and ENODEV on an interface that doesn't exist; a TCP or UDP connect to it fails with EINVAL without a scope and ENETUNREACH with one; a datagram sent to it without a scope goes nowhere, and with one fails with ENETUNREACH.
    async fn a_link_local_address_needs_a_scope_and_has_no_route() {
        let ll = link_local();
        for ty in [Type::STREAM, Type::DGRAM] {
            for (scope, err) in [(0, libc::EINVAL), (1, libc::EADDRNOTAVAIL), (99, libc::ENODEV)] {
                let s = Socket::new(Domain::IPV6, ty, None).unwrap();
                assert_eq!(errno(s.bind(&v6(ll, 0, 0, scope))), Some(err), "{ty:?} scope {scope}");
            }
            for (scope, err) in [(0, libc::EINVAL), (1, libc::ENETUNREACH)] {
                let s = Socket::new(Domain::IPV6, ty, None).unwrap();
                assert_eq!(errno(s.connect(&v6(ll, 9, 0, scope))), Some(err), "{ty:?} scope {scope}");
            }
        }
        let u = Socket::new(Domain::IPV6, Type::DGRAM, None).unwrap();
        assert_eq!(u.send_to(b"x", &v6(ll, 9, 0, 0)).unwrap(), 1);
        assert_eq!(errno(u.send_to(b"x", &v6(ll, 9, 0, 1))), Some(libc::ENETUNREACH));
    }
}
