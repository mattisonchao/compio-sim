//! UDP socket semantics.

use std::io::ErrorKind;
use std::net::Ipv4Addr;
use std::time::Duration;

use compio::BufResult;
use compio::io::ancillary::{AncillaryBuf, AncillaryIter};
use compio::net::UdpSocket;
use compio::time::timeout;
use compio_sim_conformance::conformance;

const ANY_LOCAL: (Ipv4Addr, u16) = (Ipv4Addr::LOCALHOST, 0);

async fn bound() -> UdpSocket {
    UdpSocket::bind(ANY_LOCAL).await.unwrap()
}

conformance! {
    /// Pins: binding port 0 assigns a port; binding a taken port fails with AddrInUse.
    async fn bind_port_zero_and_in_use() {
        let a = bound().await;
        let addr = a.local_addr().unwrap();
        assert_ne!(addr.port(), 0);
        assert_eq!(UdpSocket::bind(addr).await.unwrap_err().kind(), ErrorKind::AddrInUse);
    }

    /// Pins: send_to delivers one datagram and recv_from reports its length and source address.
    async fn send_to_recv_from() {
        let (a, b) = (bound().await, bound().await);
        let BufResult(n, _) = a.send_to(b"hello", b.local_addr().unwrap()).await;
        assert_eq!(n.unwrap(), 5);
        let BufResult(res, buf) = b.recv_from(Vec::with_capacity(64)).await;
        let (n, from) = res.unwrap();
        assert_eq!(n, 5);
        assert_eq!(buf, b"hello");
        assert_eq!(from, a.local_addr().unwrap());
    }

    /// Pins: datagram boundaries are preserved; each recv returns exactly one datagram, in order.
    async fn message_boundaries() {
        let (a, b) = (bound().await, bound().await);
        let to = b.local_addr().unwrap();
        for msg in [&b"a"[..], b"bb", b"ccc"] {
            a.send_to(msg.to_vec(), to).await.0.unwrap();
        }
        for msg in [&b"a"[..], b"bb", b"ccc"] {
            let BufResult(res, buf) = b.recv_from(Vec::with_capacity(64)).await;
            assert_eq!(res.unwrap().0, msg.len());
            assert_eq!(buf, msg);
        }
    }

    /// Pins: a zero-length datagram is delivered and received as 0 bytes.
    async fn empty_datagram() {
        let (a, b) = (bound().await, bound().await);
        a.send_to(Vec::new(), b.local_addr().unwrap()).await.0.unwrap();
        a.send_to(b"x".to_vec(), b.local_addr().unwrap()).await.0.unwrap();
        let BufResult(res, _) = b.recv_from(Vec::with_capacity(8)).await;
        assert_eq!(res.unwrap().0, 0);
        let BufResult(res, _) = b.recv_from(Vec::with_capacity(8)).await;
        assert_eq!(res.unwrap().0, 1);
    }

    /// Pins: a short buffer truncates the datagram: recv returns the buffer size and the rest is discarded.
    async fn short_buffer_truncates() {
        let (a, b) = (bound().await, bound().await);
        let to = b.local_addr().unwrap();
        a.send_to(b"0123456789".to_vec(), to).await.0.unwrap();
        a.send_to(b"next".to_vec(), to).await.0.unwrap();
        let BufResult(res, buf) = b.recv_from(Vec::with_capacity(4)).await;
        assert_eq!(res.unwrap().0, 4);
        assert_eq!(buf, b"0123");
        let BufResult(res, buf) = b.recv_from(Vec::with_capacity(64)).await;
        assert_eq!(res.unwrap().0, 4);
        assert_eq!(buf, b"next");
    }

    /// Pins: connect sets peer_addr and enables send/recv without an address.
    async fn connect_then_send() {
        let (a, b) = (bound().await, bound().await);
        assert_eq!(a.peer_addr().unwrap_err().kind(), ErrorKind::NotConnected);
        a.connect(b.local_addr().unwrap()).await.unwrap();
        assert_eq!(a.peer_addr().unwrap(), b.local_addr().unwrap());
        b.connect(a.local_addr().unwrap()).await.unwrap();
        a.send(b"ping".to_vec()).await.0.unwrap();
        let BufResult(n, buf) = b.recv(Vec::with_capacity(16)).await;
        assert_eq!(n.unwrap(), 4);
        assert_eq!(buf, b"ping");
    }

    /// Pins: a connected socket drops datagrams from any address other than its peer.
    async fn connected_filters_other_sources() {
        let (a, b, stranger) = (bound().await, bound().await, bound().await);
        a.connect(b.local_addr().unwrap()).await.unwrap();
        stranger.send_to(b"noise".to_vec(), a.local_addr().unwrap()).await.0.unwrap();
        b.send_to(b"real".to_vec(), a.local_addr().unwrap()).await.0.unwrap();
        let BufResult(res, buf) = a.recv_from(Vec::with_capacity(16)).await;
        assert_eq!(res.unwrap().1, b.local_addr().unwrap());
        assert_eq!(buf, b"real");
    }

    /// Pins: on an unconnected socket, sending to a closed port succeeds and no error surfaces later.
    async fn send_to_closed_port_is_silent() {
        let a = bound().await;
        let dead = bound().await.local_addr().unwrap();
        let BufResult(n, _) = a.send_to(b"lost".to_vec(), dead).await;
        assert_eq!(n.unwrap(), 4);
        // Give any ICMP error time to arrive, then show the socket is still clean.
        compio::time::sleep(Duration::from_millis(20)).await;
        a.send_to(b"self".to_vec(), a.local_addr().unwrap()).await.0.unwrap();
        let BufResult(res, buf) = a.recv_from(Vec::with_capacity(8)).await;
        assert_eq!(res.unwrap().0, 4);
        assert_eq!(buf, b"self");
    }

    /// Pins: on a connected socket, a send to a closed port makes a later recv fail with ConnectionRefused.
    async fn connected_send_to_closed_port_refused() {
        let a = bound().await;
        let dead = bound().await.local_addr().unwrap();
        a.connect(dead).await.unwrap();
        a.send(b"lost".to_vec()).await.0.unwrap();
        let res = timeout(Duration::from_secs(2), a.recv(Vec::with_capacity(8)))
            .await
            .expect("recv timed out");
        assert_eq!(res.0.unwrap_err().kind(), ErrorKind::ConnectionRefused);
    }

    /// Pins: with IP_PKTINFO and IP_RECVTOS on, recvmsg reports the datagram's destination address and the sender's TOS byte.
    async fn pktinfo_and_tos_control_messages() {
        let (a, b) = (bound().await, bound().await);
        // SAFETY: each option takes an `int`.
        #[allow(unsafe_code)]
        unsafe {
            b.set_socket_option(libc::IPPROTO_IP, libc::IP_PKTINFO, &1i32).unwrap();
            b.set_socket_option(libc::IPPROTO_IP, libc::IP_RECVTOS, &1i32).unwrap();
            // ECT(0) in the ECN bits.
            a.set_socket_option(libc::IPPROTO_IP, libc::IP_TOS, &2i32).unwrap();
        }
        a.send_to(b"x".to_vec(), b.local_addr().unwrap()).await.0.unwrap();
        let BufResult(res, (_, control)) =
            b.recv_msg(Vec::with_capacity(8), AncillaryBuf::<128>::new()).await;
        let (n, _, from, _) = res.unwrap();
        assert_eq!((n, from), (1, a.local_addr().unwrap()));
        let (mut dest, mut tos) = (None, None);
        // SAFETY: `control` holds what recvmsg wrote.
        #[allow(unsafe_code)]
        for cmsg in unsafe { AncillaryIter::new(&control) } {
            match (cmsg.level(), cmsg.ty()) {
                (libc::IPPROTO_IP, libc::IP_PKTINFO) => {
                    let info = cmsg.data::<libc::in_pktinfo>().unwrap();
                    dest = Some(Ipv4Addr::from(info.ipi_addr.s_addr.to_ne_bytes()));
                }
                (libc::IPPROTO_IP, libc::IP_TOS) => tos = Some(cmsg.data::<u8>().unwrap()),
                other => panic!("unexpected control message {other:?}"),
            }
        }
        assert_eq!(dest, Some(Ipv4Addr::LOCALHOST));
        assert_eq!(tos, Some(2));
    }

    /// Pins: an IPv6-only UDP socket refuses to bind an IPv4-mapped address
    /// with EINVAL, and a dual-stack one binds it.
    async fn mapped_bind_follows_ipv6_only() {
        use socket2::{Domain, Socket, Type};
        let mapped: std::net::SocketAddr = (Ipv4Addr::LOCALHOST.to_ipv6_mapped(), 0).into();
        let only = Socket::new(Domain::IPV6, Type::DGRAM, None).unwrap();
        only.set_only_v6(true).unwrap();
        let err = only.bind(&mapped.into()).unwrap_err();
        assert_eq!(err.raw_os_error(), Some(libc::EINVAL));

        let dual = Socket::new(Domain::IPV6, Type::DGRAM, None).unwrap();
        dual.set_only_v6(false).unwrap();
        dual.bind(&mapped.into()).unwrap();
        let local = dual.local_addr().unwrap().as_socket().unwrap();
        assert_eq!(local.ip(), Ipv4Addr::LOCALHOST.to_ipv6_mapped());
    }
}
