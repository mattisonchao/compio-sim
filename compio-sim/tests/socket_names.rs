//! `getsockname` and `getpeername` on compio's fds, with `--cfg compio_sim`.
#![cfg(all(compio_sim, target_os = "linux"))]
#![allow(unsafe_code)]

use std::net::SocketAddr;
use std::os::fd::{AsRawFd, BorrowedFd, RawFd};
use std::time::Duration;

use compio::net::{TcpListener, TcpStream, UdpSocket};
use compio_sim::{Builder, machine, process};
use socket2::SockRef;

/// A machine named `quiet` that accepts TCP connections on port 80 and
/// keeps them open.
async fn quiet_machine() {
    let dc = machine::add_datacenter();
    let m = machine::add("quiet", dc);
    process::spawn_on(m, "quiet", || async {
        let listener = TcpListener::bind("0.0.0.0:80").await.unwrap();
        let mut held = Vec::new();
        loop {
            held.push(listener.accept().await.unwrap().0);
        }
    });
    compio::time::sleep(Duration::from_millis(1)).await;
}

/// The address `getpeername` gives for `fd`, as code that scans fds sees it.
fn peer_of(fd: RawFd) -> Option<SocketAddr> {
    // SAFETY: the fd is only borrowed for the call; a closed one fails.
    let fd = unsafe { BorrowedFd::borrow_raw(fd) };
    SockRef::from(&fd).peer_addr().ok()?.as_socket()
}

#[test]
fn names_of_a_connection_come_from_the_world() {
    Builder::new()
        .seed(0)
        .build()
        .unwrap()
        .block_on(async {
            quiet_machine().await;
            let conn = TcpStream::connect("quiet:80").await.unwrap();
            let sock = SockRef::from(&conn);
            assert_eq!(
                sock.local_addr().unwrap().as_socket(),
                Some(conn.local_addr().unwrap())
            );
            assert_eq!(
                sock.peer_addr().unwrap().as_socket(),
                Some(conn.peer_addr().unwrap())
            );

            // Find the connection by its peer, scanning every fd number.
            let server = conn.peer_addr().unwrap();
            let found: Vec<_> = (0..1024)
                .filter(|&fd| peer_of(fd) == Some(server))
                .collect();
            assert_eq!(found, vec![conn.as_raw_fd()]);
        })
        .unwrap();
}

#[test]
fn an_unconnected_socket_has_no_peer() {
    Builder::new()
        .seed(0)
        .build()
        .unwrap()
        .block_on(async {
            let listener = TcpListener::bind("127.0.0.1:80").await.unwrap();
            let sock = SockRef::from(&listener);
            assert_eq!(
                sock.local_addr().unwrap().as_socket(),
                Some("127.0.0.1:80".parse().unwrap())
            );
            let err = sock.peer_addr().unwrap_err();
            assert_eq!(err.raw_os_error(), Some(libc::ENOTCONN));
        })
        .unwrap();
}

#[test]
fn a_short_buffer_gets_the_truncated_name_and_its_full_length() {
    Builder::new()
        .seed(0)
        .build()
        .unwrap()
        .block_on(async {
            let udp = UdpSocket::bind("[::1]:53").await.unwrap();
            let mut buf = [0u8; 4];
            let mut len = buf.len() as libc::socklen_t;
            // SAFETY: `buf` has `len` bytes.
            let res =
                unsafe { libc::getsockname(udp.as_raw_fd(), buf.as_mut_ptr().cast(), &mut len) };
            assert_eq!(res, 0);
            assert_eq!(len as usize, size_of::<libc::sockaddr_in6>());
            // `sa_family`, then the port in network byte order.
            assert_eq!(u16::from_ne_bytes([buf[0], buf[1]]), libc::AF_INET6 as u16);
            assert_eq!(u16::from_be_bytes([buf[2], buf[3]]), 53);
        })
        .unwrap();
}

#[test]
fn a_real_socket_outside_a_simulation_still_reaches_the_kernel() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    assert_ne!(port, 0);
    let err = SockRef::from(&listener).peer_addr().unwrap_err();
    assert_eq!(err.raw_os_error(), Some(libc::ENOTCONN));
}

/// Connects to a new loopback listener on port 80 and returns both ends.
async fn loopback_pair() -> (TcpStream, TcpStream) {
    let listener = TcpListener::bind("127.0.0.1:80").await.unwrap();
    let connect = compio::runtime::spawn(TcpStream::connect("127.0.0.1:80"));
    let (accepted, _) = listener.accept().await.unwrap();
    (connect.await.unwrap().unwrap(), accepted)
}

/// The fds whose local and peer addresses are `local` and `peer`.
fn scan(local: SocketAddr, peer: SocketAddr) -> Vec<RawFd> {
    (0..1024)
        .filter(|&fd| {
            // SAFETY: as in `peer_of`.
            let fd = unsafe { BorrowedFd::borrow_raw(fd) };
            let sock = SockRef::from(&fd);
            sock.local_addr().ok().and_then(|a| a.as_socket()) == Some(local)
                && sock.peer_addr().ok().and_then(|a| a.as_socket()) == Some(peer)
        })
        .collect()
}

#[test]
fn each_process_sees_only_its_own_sockets() {
    Builder::new()
        .seed(0)
        .build()
        .unwrap()
        .block_on(async {
            // The root host and a machine each hold a loopback connection,
            // and the two may get the same pair of addresses.
            let (client, _server) = loopback_pair().await;
            let (local, peer) = (client.local_addr().unwrap(), client.peer_addr().unwrap());
            let dc = machine::add_datacenter();
            let m = machine::add("twin", dc);
            let theirs = process::spawn_on(m, "twin", move || async move {
                let (client, _server) = loopback_pair().await;
                let (l, p) = (client.local_addr().unwrap(), client.peer_addr().unwrap());
                assert_eq!(scan(l, p), vec![client.as_raw_fd()]);
                std::future::pending::<()>().await;
            });
            compio::time::sleep(Duration::from_millis(10)).await;
            assert!(process::is_alive(theirs));
            assert_eq!(scan(local, peer), vec![client.as_raw_fd()]);
        })
        .unwrap();
}

#[test]
fn another_process_s_socket_is_a_bad_fd() {
    Builder::new()
        .seed(0)
        .build()
        .unwrap()
        .block_on(async {
            let dc = machine::add_datacenter();
            let m = machine::add("other", dc);
            let (tx, rx) = std::sync::mpsc::channel();
            process::spawn_on(m, "other", move || {
                let tx = tx.clone();
                async move {
                    let listener = TcpListener::bind("0.0.0.0:80").await.unwrap();
                    tx.send(listener.as_raw_fd()).unwrap();
                    std::future::pending::<()>().await;
                }
            });
            compio::time::sleep(Duration::from_millis(10)).await;
            let fd = rx.try_recv().unwrap();
            // SAFETY: borrowed for the call only.
            let fd = unsafe { BorrowedFd::borrow_raw(fd) };
            let err = SockRef::from(&fd).local_addr().unwrap_err();
            assert_eq!(err.raw_os_error(), Some(libc::EBADF));
        })
        .unwrap();
}
