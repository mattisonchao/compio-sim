//! UDP multicast and broadcast on one host: group membership and its
//! errors, the multicast TTL and loop options, and `SO_BROADCAST`.

use std::io::ErrorKind;
use std::net::{Ipv4Addr, Ipv6Addr};
use std::os::fd::AsRawFd;
use std::time::Duration;

use compio::BufResult;
use compio::net::{TcpListener, UdpSocket};
use compio::time::timeout;
use compio_sim_conformance::conformance;
use socket2::SockRef;

/// The groups the cases use, one each: cases run at once on one kernel, and
/// with `IP_MULTICAST_ALL` a socket would take a group another case joined.
const LOOP_GROUP: Ipv4Addr = Ipv4Addr::new(239, 255, 42, 1);
const LEAVE_GROUP: Ipv4Addr = Ipv4Addr::new(239, 255, 42, 2);
const GROUP: Ipv4Addr = Ipv4Addr::new(239, 255, 42, 99);
const ALL_GROUP: Ipv4Addr = Ipv4Addr::new(239, 255, 42, 3);
const ANY: Ipv4Addr = Ipv4Addr::UNSPECIFIED;

/// Linux's `IPV6_MULTICAST_ALL`, which libc lacks.
const IPV6_MULTICAST_ALL: i32 = 29;

/// A socket bound to the wildcard address on a port of its own, joined to
/// `group`. With `IP_MULTICAST_ALL` off it takes only the groups it joined
/// itself, not those other sockets of the host (other cases running at
/// once, other programs) joined.
async fn member(group: Ipv4Addr) -> UdpSocket {
    let socket = UdpSocket::bind((ANY, 0)).await.unwrap();
    let s = SockRef::from(&socket);
    s.set_multicast_all_v4(false).unwrap();
    s.join_multicast_v4(&group, &ANY).unwrap();
    socket
}

/// The int value of option `name` at `level` of `fd`, or the errno.
fn int_option(fd: i32, level: i32, name: i32) -> Result<i32, i32> {
    let mut value: i32 = 0;
    let mut len = size_of::<i32>() as libc::socklen_t;
    // SAFETY: a plain getsockopt into a local int.
    #[allow(unsafe_code)]
    let r = unsafe { libc::getsockopt(fd, level, name, (&raw mut value).cast(), &raw mut len) };
    if r == 0 { Ok(value) } else { Err(errno()) }
}

/// Set option `name` at `level` of `fd` to the raw `value`, or the errno.
fn set_option(fd: i32, level: i32, name: i32, value: &[u8]) -> Result<(), i32> {
    let len = value.len() as libc::socklen_t;
    // SAFETY: a plain setsockopt from a valid buffer.
    #[allow(unsafe_code)]
    let r = unsafe { libc::setsockopt(fd, level, name, value.as_ptr().cast(), len) };
    if r == 0 { Ok(()) } else { Err(errno()) }
}

fn errno() -> i32 {
    std::io::Error::last_os_error().raw_os_error().unwrap_or(0)
}

/// What `socket` receives within half a second, if anything.
async fn received(socket: &UdpSocket) -> Option<Vec<u8>> {
    let BufResult(res, buf) = timeout(
        Duration::from_millis(500),
        socket.recv_from(Vec::with_capacity(16)),
    )
    .await
    .ok()?;
    res.unwrap();
    Some(buf)
}

conformance! {
    /// Pins: with IP_MULTICAST_LOOP off on the sender, a member on its host gets nothing.
    async fn multicast_loop_off_keeps_it_away() {
        let member = member(LOOP_GROUP).await;
        let port = member.local_addr().unwrap().port();
        let sender = UdpSocket::bind((ANY, 0)).await.unwrap();
        SockRef::from(&sender).set_multicast_loop_v4(false).unwrap();
        sender.send_to(b"not looped".to_vec(), (LOOP_GROUP, port)).await.0.unwrap();
        assert_eq!(received(&member).await, None);
    }

    /// Pins: after IP_DROP_MEMBERSHIP, a socket no longer receives its group.
    async fn leaving_stops_delivery() {
        let member = member(LEAVE_GROUP).await;
        let port = member.local_addr().unwrap().port();
        SockRef::from(&member).leave_multicast_v4(&LEAVE_GROUP, &ANY).unwrap();
        let sender = UdpSocket::bind((ANY, 0)).await.unwrap();
        sender.send_to(b"gone".to_vec(), (LEAVE_GROUP, port)).await.0.unwrap();
        assert_eq!(received(&member).await, None);
    }

    /// Pins: joining a group twice fails with EADDRINUSE, leaving one not joined with EADDRNOTAVAIL, joining a unicast address with EINVAL.
    async fn membership_errors() {
        let socket = UdpSocket::bind((ANY, 0)).await.unwrap();
        let s = SockRef::from(&socket);
        let err = s.leave_multicast_v4(&GROUP, &ANY).unwrap_err();
        assert_eq!(err.raw_os_error(), Some(libc::EADDRNOTAVAIL));
        s.join_multicast_v4(&GROUP, &ANY).unwrap();
        let err = s.join_multicast_v4(&GROUP, &ANY).unwrap_err();
        assert_eq!(err.raw_os_error(), Some(libc::EADDRINUSE));
        let err = s.join_multicast_v4(&Ipv4Addr::new(10, 1, 2, 3), &ANY).unwrap_err();
        assert_eq!(err.raw_os_error(), Some(libc::EINVAL));
    }

    /// Pins: a TCP socket can't join a group: EPROTO.
    async fn tcp_cannot_join() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let err = SockRef::from(&listener).join_multicast_v4(&GROUP, &ANY).unwrap_err();
        assert_eq!(err.raw_os_error(), Some(libc::EPROTO));
    }

    /// Pins: IPV6_ADD_MEMBERSHIP of a unicast address fails with EINVAL.
    async fn ipv6_unicast_join_is_invalid() {
        let socket = UdpSocket::bind((Ipv6Addr::UNSPECIFIED, 0)).await.unwrap();
        let err = SockRef::from(&socket).join_multicast_v6(&Ipv6Addr::LOCALHOST, 0).unwrap_err();
        assert_eq!(err.raw_os_error(), Some(libc::EINVAL));
    }

    /// Pins: the multicast TTL and hop limit default to 1, loop is on, broadcast off; a TTL past 255 is EINVAL.
    async fn multicast_option_defaults() {
        let v4 = UdpSocket::bind((ANY, 0)).await.unwrap();
        let s = SockRef::from(&v4);
        assert_eq!(s.multicast_ttl_v4().unwrap(), 1);
        assert!(s.multicast_loop_v4().unwrap());
        assert!(!s.broadcast().unwrap());
        assert!(s.multicast_all_v4().unwrap());
        s.set_multicast_ttl_v4(64).unwrap();
        assert_eq!(s.multicast_ttl_v4().unwrap(), 64);
        let err = s.set_multicast_ttl_v4(256).unwrap_err();
        assert_eq!(err.raw_os_error(), Some(libc::EINVAL));
        let v6 = UdpSocket::bind((Ipv6Addr::UNSPECIFIED, 0)).await.unwrap();
        let s = SockRef::from(&v6);
        assert_eq!(s.multicast_hops_v6().unwrap(), 1);
        assert!(s.multicast_loop_v6().unwrap());
    }

    /// Pins: sending to or connecting to the broadcast address without SO_BROADCAST fails with EACCES (PermissionDenied).
    async fn broadcast_needs_so_broadcast() {
        let socket = UdpSocket::bind((ANY, 0)).await.unwrap();
        let err = socket.send_to(b"no".to_vec(), (Ipv4Addr::BROADCAST, 9)).await.0.unwrap_err();
        assert_eq!(err.kind(), ErrorKind::PermissionDenied);
        let err = socket.connect((Ipv4Addr::BROADCAST, 9)).await.unwrap_err();
        assert_eq!(err.kind(), ErrorKind::PermissionDenied);
        SockRef::from(&socket).set_broadcast(true).unwrap();
        assert!(SockRef::from(&socket).broadcast().unwrap());
        socket.send_to(b"yes".to_vec(), (Ipv4Addr::BROADCAST, 9)).await.0.unwrap();
    }

    /// Pins: IP_MULTICAST_ALL is on for an IPv4 socket and off for an IPv6 one, and takes only 0 or 1 (else EINVAL); an IPv6 socket's IPV6_MULTICAST_ALL is on, and is a switch.
    async fn multicast_all_per_family() {
        let v4 = UdpSocket::bind((ANY, 0)).await.unwrap();
        let v6 = UdpSocket::bind((Ipv6Addr::UNSPECIFIED, 0)).await.unwrap();
        let (fd4, fd6) = (v4.as_raw_fd(), v6.as_raw_fd());
        assert_eq!(int_option(fd4, libc::IPPROTO_IP, libc::IP_MULTICAST_ALL), Ok(1));
        assert_eq!(int_option(fd6, libc::IPPROTO_IP, libc::IP_MULTICAST_ALL), Ok(0));
        for bad in [&2i32.to_ne_bytes()[..], &(-1i32).to_ne_bytes(), &[2u8]] {
            let set = set_option(fd4, libc::IPPROTO_IP, libc::IP_MULTICAST_ALL, bad);
            assert_eq!(set, Err(libc::EINVAL), "{bad:?}");
        }
        assert_eq!(int_option(fd6, libc::IPPROTO_IPV6, IPV6_MULTICAST_ALL), Ok(1));
        set_option(fd6, libc::IPPROTO_IPV6, IPV6_MULTICAST_ALL, &0i32.to_ne_bytes()).unwrap();
        assert_eq!(int_option(fd6, libc::IPPROTO_IPV6, IPV6_MULTICAST_ALL), Ok(0));
        set_option(fd6, libc::IPPROTO_IPV6, IPV6_MULTICAST_ALL, &2i32.to_ne_bytes()).unwrap();
        assert_eq!(int_option(fd6, libc::IPPROTO_IPV6, IPV6_MULTICAST_ALL), Ok(1));
    }


    /// Pins: a dual-stack IPv6 socket, with IP_MULTICAST_ALL off by default, takes no IPv4 group it didn't join although another socket of the host did; with it on, it does.
    async fn a_dual_stack_socket_takes_ipv4_groups_with_multicast_all() {
        let member = UdpSocket::bind((ANY, 0)).await.unwrap();
        let m = SockRef::from(&member);
        m.set_multicast_all_v4(false).unwrap();
        m.join_multicast_v4(&ALL_GROUP, &Ipv4Addr::LOCALHOST).unwrap();
        let dual = UdpSocket::bind((Ipv6Addr::UNSPECIFIED, 0)).await.unwrap();
        let port = dual.local_addr().unwrap().port();
        let sender = UdpSocket::bind((ANY, 0)).await.unwrap();
        SockRef::from(&sender).set_multicast_if_v4(&Ipv4Addr::LOCALHOST).unwrap();
        sender.send_to(b"a".to_vec(), (ALL_GROUP, port)).await.0.unwrap();
        assert_eq!(received(&dual).await, None);
        SockRef::from(&dual).set_multicast_all_v4(true).unwrap();
        sender.send_to(b"b".to_vec(), (ALL_GROUP, port)).await.0.unwrap();
        assert_eq!(received(&dual).await.as_deref(), Some(&b"b"[..]));
    }


    /// Pins: an IPv4 socket joins at most 20 groups (net.ipv4.igmp_max_memberships): the next join fails with ENOBUFS, until it leaves one.
    async fn twenty_ipv4_memberships_per_socket() {
        let socket = UdpSocket::bind((ANY, 0)).await.unwrap();
        let s = SockRef::from(&socket);
        s.set_multicast_all_v4(false).unwrap();
        let group = |i: u8| Ipv4Addr::new(239, 255, 45, i);
        for i in 0..20 {
            s.join_multicast_v4(&group(i), &ANY).unwrap();
        }
        let err = s.join_multicast_v4(&group(20), &ANY).unwrap_err();
        assert_eq!(err.raw_os_error(), Some(libc::ENOBUFS));
        s.leave_multicast_v4(&group(0), &ANY).unwrap();
        s.join_multicast_v4(&group(20), &ANY).unwrap();
    }
}
