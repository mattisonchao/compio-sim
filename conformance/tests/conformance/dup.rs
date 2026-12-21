//! Duplicated socket fds (`try_clone`, `dup`, `dup2`, `fcntl(F_DUPFD)`):
//! every duplicate refers to the same socket, which stays open until the last
//! of them is closed.

use std::io::ErrorKind;
use std::net::{Ipv4Addr, SocketAddr};
use std::os::fd::{AsRawFd, BorrowedFd, IntoRawFd};

use compio::BufResult;
use compio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use compio::net::{TcpListener, TcpStream, UdpSocket};
use compio_sim_conformance::conformance;
use socket2::SockRef;

const ANY_LOCAL: (Ipv4Addr, u16) = (Ipv4Addr::LOCALHOST, 0);

fn local_addr_of(fd: i32) -> SocketAddr {
    // SAFETY: the caller keeps `fd` open for the call.
    #[allow(unsafe_code)]
    let fd = unsafe { BorrowedFd::borrow_raw(fd) };
    SockRef::from(&fd)
        .local_addr()
        .unwrap()
        .as_socket()
        .unwrap()
}

conformance! {
    /// Pins: a cloned listener shares its socket: same address, options set
    /// through one read back through the other, and the clone keeps
    /// accepting and holding the address once the original is closed.
    async fn a_cloned_listener_outlives_the_original() {
        let original = std::net::TcpListener::bind(ANY_LOCAL).unwrap();
        let addr = original.local_addr().unwrap();
        let clone = original.try_clone().unwrap();
        assert_eq!(clone.local_addr().unwrap(), addr);
        clone.set_ttl(17).unwrap();
        assert_eq!(original.ttl().unwrap(), 17);
        drop(original);
        let err = std::net::TcpListener::bind(addr).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::AddrInUse);
        let listener = TcpListener::from_std(clone).unwrap();
        let mut client = TcpStream::connect(addr).await.unwrap();
        let (mut server, _) = listener.accept().await.unwrap();
        client.write_all(b"hi".to_vec()).await.unwrap();
        let BufResult(res, buf) = server.read_exact(vec![0u8; 2]).await;
        res.unwrap();
        assert_eq!(buf, b"hi");
    }

    /// Pins: closing one fd of a cloned stream neither shuts the connection
    /// down nor resets it; the last close sends the FIN.
    async fn a_cloned_stream_closes_with_its_last_fd() {
        let listener = TcpListener::bind(ANY_LOCAL).await.unwrap();
        let addr = listener.local_addr().unwrap();
        let original = std::net::TcpStream::connect(addr).unwrap();
        let (mut server, _) = listener.accept().await.unwrap();
        let clone = original.try_clone().unwrap();
        drop(original);
        let mut client = TcpStream::from_std(clone).unwrap();
        client.write_all(b"ping".to_vec()).await.unwrap();
        let BufResult(res, buf) = server.read_exact(vec![0u8; 4]).await;
        res.unwrap();
        assert_eq!(buf, b"ping");
        server.write_all(b"pong".to_vec()).await.unwrap();
        let BufResult(res, buf) = client.read_exact(vec![0u8; 4]).await;
        res.unwrap();
        assert_eq!(buf, b"pong");
        drop(client);
        let BufResult(n, _) = server.read(vec![0u8; 8]).await;
        assert_eq!(n.unwrap(), 0);
    }

    /// Pins: a cloned UDP socket sends from the original's address, and a
    /// datagram to that address is read through the original.
    async fn a_cloned_udp_socket_is_the_same_endpoint() {
        let peer = UdpSocket::bind(ANY_LOCAL).await.unwrap();
        let peer_addr = peer.local_addr().unwrap();
        let original = std::net::UdpSocket::bind(ANY_LOCAL).unwrap();
        let addr = original.local_addr().unwrap();
        let clone = UdpSocket::from_std(original.try_clone().unwrap()).unwrap();
        clone.send_to(b"x".to_vec(), peer_addr).await.unwrap();
        let BufResult(res, _) = peer.recv_from(Vec::with_capacity(8)).await;
        assert_eq!(res.unwrap().1, addr);
        peer.send_to(b"y".to_vec(), addr).await.unwrap();
        drop(clone);
        let original = UdpSocket::from_std(original).unwrap();
        let BufResult(res, buf) = original.recv_from(Vec::with_capacity(8)).await;
        assert_eq!(res.unwrap(), (1, peer_addr));
        assert_eq!(buf, b"y");
    }

    /// Pins: `F_DUPFD` returns an fd at or above its argument and
    /// `F_DUPFD_CLOEXEC` sets close-on-exec; closing the duplicates leaves the
    /// original holding its address.
    async fn f_dupfd_duplicates_keep_libc_semantics() {
        let socket = std::net::UdpSocket::bind(ANY_LOCAL).unwrap();
        let addr = socket.local_addr().unwrap();
        let fd = socket.as_raw_fd();
        // SAFETY: plain fd calls on an fd this test owns.
        #[allow(unsafe_code)]
        let (high, cloexec) = unsafe {
            (
                libc::fcntl(fd, libc::F_DUPFD, 300),
                libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 400),
            )
        };
        assert!(high >= 300, "{high}");
        assert!(cloexec >= 400, "{cloexec}");
        // SAFETY: as above.
        #[allow(unsafe_code)]
        let flags = unsafe { libc::fcntl(cloexec, libc::F_GETFD) };
        assert_eq!(flags & libc::FD_CLOEXEC, libc::FD_CLOEXEC);
        for dup in [high, cloexec] {
            assert_eq!(local_addr_of(dup), addr);
            // SAFETY: each duplicate is closed once.
            #[allow(unsafe_code)]
            let rc = unsafe { libc::close(dup) };
            assert_eq!(rc, 0);
        }
        let err = std::net::UdpSocket::bind(addr).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::AddrInUse);
    }

    /// Pins: `dup2` onto a socket's fd closes that socket, freeing its
    /// address, and the number then names the duplicated socket.
    async fn dup2_onto_a_socket_frees_its_address() {
        let replaced = std::net::UdpSocket::bind(ANY_LOCAL).unwrap();
        let replaced_addr = replaced.local_addr().unwrap();
        let replaced = replaced.into_raw_fd();
        let kept = std::net::UdpSocket::bind(ANY_LOCAL).unwrap();
        // SAFETY: `replaced` is owned here and replaced by the call.
        #[allow(unsafe_code)]
        let result = unsafe { libc::dup2(kept.as_raw_fd(), replaced) };
        assert_eq!(result, replaced);
        assert_eq!(local_addr_of(replaced), kept.local_addr().unwrap());
        drop(std::net::UdpSocket::bind(replaced_addr).unwrap());
        // SAFETY: `replaced` is closed once.
        #[allow(unsafe_code)]
        let rc = unsafe { libc::close(replaced) };
        assert_eq!(rc, 0);
    }
}
