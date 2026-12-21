//! Duplicates of simulated sockets' fds (`dup`, `dup2`, `dup3`,
//! `fcntl(F_DUPFD)` and std's `try_clone`), with `--cfg compio_sim`: every
//! duplicate refers to the same simulated socket, which stays open until the
//! last of them is closed.
#![cfg(all(compio_sim, target_os = "linux"))]
#![allow(unsafe_code)]

use std::cell::RefCell;
use std::io::ErrorKind;
use std::net::{Ipv4Addr, SocketAddr};
use std::os::fd::{AsRawFd, BorrowedFd, FromRawFd, IntoRawFd, OwnedFd, RawFd};
use std::rc::Rc;
use std::time::Duration;

use compio::BufResult;
use compio::io::{AsyncReadExt, AsyncWriteExt};
use compio::net::{TcpListener, TcpSocket, TcpStream, UdpSocket};
use compio_sim::Builder;
use socket2::SockRef;

fn run(f: impl AsyncFn()) {
    for seed in 0..4 {
        Builder::new()
            .seed(seed)
            .build()
            .unwrap()
            .block_on(async { f().await })
            .unwrap();
    }
}

fn local(port: u16) -> SocketAddr {
    SocketAddr::from((Ipv4Addr::LOCALHOST, port))
}

fn local_addr(fd: RawFd) -> SocketAddr {
    // SAFETY: the caller keeps `fd` open for the call.
    let fd = unsafe { BorrowedFd::borrow_raw(fd) };
    SockRef::from(&fd)
        .local_addr()
        .unwrap()
        .as_socket()
        .unwrap()
}

#[test]
fn a_cloned_listener_shares_the_socket_and_holds_its_address() {
    run(async || {
        let original = std::net::TcpListener::bind(local(80)).unwrap();
        let clone = original.try_clone().unwrap();
        assert_ne!(clone.as_raw_fd(), original.as_raw_fd());
        assert_eq!(clone.local_addr().unwrap(), local(80));
        // An option set through one is seen through the other.
        clone.set_ttl(17).unwrap();
        assert_eq!(original.ttl().unwrap(), 17);
        // Closing the original leaves the clone listening, and the address
        // held.
        drop(original);
        let err = std::net::TcpListener::bind(local(80)).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::AddrInUse);
        let listener = TcpListener::from_std(clone).unwrap();
        let mut client = TcpStream::connect(local(80)).await.unwrap();
        let (mut server, _) = listener.accept().await.unwrap();
        client.write_all(b"hi".to_vec()).await.unwrap();
        let BufResult(res, buf) = server.read_exact(vec![0u8; 2]).await;
        res.unwrap();
        assert_eq!(buf, b"hi");
        // The last close frees it at once.
        drop(listener);
        std::net::TcpListener::bind(local(80)).unwrap();
    });
}

#[test]
fn a_cloned_stream_reads_and_writes_the_same_connection() {
    run(async || {
        let listener = TcpListener::bind(local(80)).await.unwrap();
        let original = std::net::TcpStream::connect(local(80)).unwrap();
        let (mut server, _) = listener.accept().await.unwrap();
        let clone = original.try_clone().unwrap();
        // Closing the original neither shuts the connection down nor resets
        // it.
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
        // The last close does: the peer reads EOF.
        drop(client);
        let BufResult(n, _) = compio::io::AsyncRead::read(&mut server, vec![0u8; 8]).await;
        assert_eq!(n.unwrap(), 0);
    });
}

#[test]
fn a_cloned_udp_socket_sends_and_receives_as_the_original() {
    run(async || {
        let peer = UdpSocket::bind(local(9001)).await.unwrap();
        let original = std::net::UdpSocket::bind(local(9000)).unwrap();
        let clone = UdpSocket::from_std(original.try_clone().unwrap()).unwrap();
        clone.send_to(b"x".to_vec(), local(9001)).await.unwrap();
        let BufResult(res, _) = peer.recv_from(Vec::with_capacity(8)).await;
        assert_eq!(res.unwrap().1, local(9000));
        peer.send_to(b"y".to_vec(), local(9000)).await.unwrap();
        drop(clone);
        let original = UdpSocket::from_std(original).unwrap();
        let BufResult(res, buf) = original.recv_from(Vec::with_capacity(8)).await;
        assert_eq!(res.unwrap(), (1, local(9001)));
        assert_eq!(buf, b"y");
    });
}

#[test]
fn f_dupfd_keeps_its_minimum_and_dup_works_on_any_number() {
    run(async || {
        let socket = std::net::UdpSocket::bind(local(9000)).unwrap();
        let fd = socket.as_raw_fd();
        // SAFETY: plain fd calls on an fd this test owns.
        let (high, cloexec, plain) = unsafe {
            (
                libc::fcntl(fd, libc::F_DUPFD, 100),
                libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 200),
                libc::dup(fd),
            )
        };
        assert!(high >= 100, "{high}");
        assert!(cloexec >= 200, "{cloexec}");
        assert!(plain >= 0, "{plain}");
        // SAFETY: as above.
        let flags = unsafe { libc::fcntl(cloexec, libc::F_GETFD) };
        assert_eq!(flags & libc::FD_CLOEXEC, libc::FD_CLOEXEC);
        for dup in [high, cloexec, plain] {
            assert_eq!(local_addr(dup), local(9000));
            // SAFETY: each duplicate is closed once.
            assert_eq!(unsafe { libc::close(dup) }, 0);
        }
        // The original still works, and still holds the address.
        assert_eq!(socket.local_addr().unwrap(), local(9000));
        let err = std::net::UdpSocket::bind(local(9000)).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::AddrInUse);
    });
}

#[test]
fn dup2_onto_a_socket_closes_it_and_takes_its_number() {
    run(async || {
        let udp = std::net::UdpSocket::bind(local(7000))
            .unwrap()
            .into_raw_fd();
        let listener = std::net::TcpListener::bind(local(80)).unwrap();
        // SAFETY: `udp` is owned here and replaced by the call.
        let result = unsafe { libc::dup2(listener.as_raw_fd(), udp) };
        assert_eq!(result, udp);
        // The UDP socket is gone, and its address with it.
        drop(std::net::UdpSocket::bind(local(7000)).unwrap());
        assert_eq!(local_addr(udp), local(80));
        // SAFETY: `udp` now names a duplicate of the listener, owned here.
        let dup = unsafe { OwnedFd::from_raw_fd(udp) };
        drop(listener);
        let listener = TcpListener::from_std(std::net::TcpListener::from(dup)).unwrap();
        let accept = compio::runtime::spawn(async move { listener.accept().await.map(drop) });
        TcpStream::connect(local(80)).await.unwrap();
        accept.await.unwrap().unwrap();
        // dup3 does the same, and rejects dup-ing onto itself.
        let a = std::net::UdpSocket::bind(local(7001)).unwrap();
        let b = std::net::UdpSocket::bind(local(7002))
            .unwrap()
            .into_raw_fd();
        // SAFETY: `b` is owned here and replaced by the call.
        let result = unsafe { libc::dup3(a.as_raw_fd(), b, libc::O_CLOEXEC) };
        assert_eq!(result, b);
        drop(std::net::UdpSocket::bind(local(7002)).unwrap());
        assert_eq!(local_addr(b), local(7001));
        // SAFETY: as above.
        let same = unsafe { libc::dup3(b, b, 0) };
        assert_eq!(same, -1);
        assert_eq!(
            std::io::Error::last_os_error().raw_os_error(),
            Some(libc::EINVAL)
        );
        // SAFETY: `b` is closed once.
        assert_eq!(unsafe { libc::close(b) }, 0);
        // `a` still holds its address.
        let err = std::net::UdpSocket::bind(local(7001)).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::AddrInUse);
    });
}

#[test]
fn a_reuseport_program_attached_through_a_clone_steers_the_group() {
    run(async || {
        let mut listeners = Vec::new();
        for _ in 0..3 {
            let socket = TcpSocket::new_v4().await.unwrap();
            socket.set_reuseport(true).unwrap();
            socket.bind(local(80)).await.unwrap();
            listeners.push(socket.listen(16).await.unwrap());
        }
        let clone = SockRef::from(&listeners[0]).try_clone().unwrap();
        let mut program = vec![libc::sock_filter {
            code: 0x06, // BPF_RET | BPF_K: always the listener at index 2.
            jt: 0,
            jf: 0,
            k: 2,
        }];
        let fprog = libc::sock_fprog {
            len: 1,
            filter: program.as_mut_ptr(),
        };
        // SAFETY: `fprog` points at `program`, which outlives the call.
        let result = unsafe {
            libc::setsockopt(
                clone.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_ATTACH_REUSEPORT_CBPF,
                std::ptr::from_ref(&fprog).cast(),
                size_of::<libc::sock_fprog>() as libc::socklen_t,
            )
        };
        assert_eq!(result, 0, "{}", std::io::Error::last_os_error());
        drop(clone);
        let log = Rc::new(RefCell::new(Vec::new()));
        for (i, listener) in listeners.into_iter().enumerate() {
            let log = log.clone();
            compio::runtime::spawn(async move {
                while let Ok((conn, _)) = listener.accept().await {
                    log.borrow_mut().push(i);
                    drop(conn);
                }
            })
            .detach();
        }
        for _ in 0..6 {
            TcpStream::connect(local(80)).await.unwrap();
        }
        compio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(*log.borrow(), vec![2; 6]);
    });
}
