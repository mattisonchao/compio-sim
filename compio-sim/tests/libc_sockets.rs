//! Sockets built through libc, with `socket2` or `std::net`, then handed to
//! compio, with `--cfg compio_sim`.
#![cfg(all(compio_sim, target_os = "linux"))]
#![allow(unsafe_code)]

use std::cell::RefCell;
use std::io;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::os::fd::{AsRawFd, BorrowedFd, FromRawFd, OwnedFd, RawFd};
use std::rc::Rc;
use std::time::Duration;

use compio::BufResult;
use compio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use compio::net::{TcpListener, TcpStream, UdpSocket};
use compio_sim::{Builder, Error, Sim, Trace, machine, net, process};
use socket2::{Domain, SockRef, Socket, Type};

fn sim(seed: u64) -> Sim {
    Builder::new().seed(seed).build().unwrap()
}

fn run(f: impl AsyncFnOnce()) {
    sim(3).block_on(async { f().await }).unwrap();
}

/// A TCP listener built the way servers build theirs: `SO_REUSEADDR`, bind,
/// listen, then adopted by compio.
fn socket2_listener(addr: SocketAddr) -> TcpListener {
    let socket = Socket::new(Domain::for_address(addr), Type::STREAM, None).unwrap();
    socket.set_reuse_address(true).unwrap();
    socket.bind(&addr.into()).unwrap();
    socket.listen(128).unwrap();
    TcpListener::from_std(socket.into()).unwrap()
}

/// Echoes every connection on `listener` back to its sender.
fn echo(listener: TcpListener) {
    compio::runtime::spawn(async move {
        loop {
            let Ok((mut conn, _)) = listener.accept().await else {
                return;
            };
            compio::runtime::spawn(async move {
                let BufResult(res, buf) = conn.read_to_end(Vec::new()).await;
                res.unwrap();
                conn.write_all(buf).await.unwrap();
                compio::io::AsyncWrite::shutdown(&mut conn).await.unwrap();
            })
            .detach();
        }
    })
    .detach();
}

/// Sends `text` over `conn` and returns what comes back.
async fn round_trip(mut conn: TcpStream, text: &str) -> String {
    conn.write_all(text.as_bytes().to_vec()).await.unwrap();
    compio::io::AsyncWrite::shutdown(&mut conn).await.unwrap();
    let BufResult(res, buf) = conn.read_to_end(Vec::new()).await;
    res.unwrap();
    String::from_utf8(buf).unwrap()
}

#[test]
fn a_socket2_listener_takes_simulated_clients() {
    let run_once = || -> Trace {
        let mut sim = sim(11);
        sim.block_on(async {
            echo(socket2_listener("127.0.0.1:80".parse().unwrap()));
            for i in 0..3 {
                let conn = TcpStream::connect("127.0.0.1:80").await.unwrap();
                let text = format!("hello {i}");
                assert_eq!(round_trip(conn, &text).await, text);
            }
        })
        .unwrap();
        sim.trace()
    };
    // Same seed, same run.
    assert_eq!(run_once(), run_once());
}

#[test]
fn a_socket2_socket_is_simulated_and_named_by_the_world() {
    run(async || {
        let socket = Socket::new(Domain::IPV4, Type::STREAM, None).unwrap();
        socket
            .bind(&"10.1.2.3:0".parse::<SocketAddr>().unwrap().into())
            .unwrap();
        let local = socket.local_addr().unwrap().as_socket().unwrap();
        // The root host binds any address, and the world picks the port.
        assert_eq!(local.ip(), IpAddr::V4(Ipv4Addr::new(10, 1, 2, 3)));
        assert_ne!(local.port(), 0);
        // A second bind of a bound socket fails as on Linux.
        let err = socket.bind(&"10.1.2.3:0".parse::<SocketAddr>().unwrap().into());
        assert_eq!(err.unwrap_err().raw_os_error(), Some(libc::EINVAL));
        // The address is taken for compio too.
        let err = TcpListener::bind(local).await.unwrap_err();
        assert_eq!(err.raw_os_error(), Some(libc::EADDRINUSE));
    });
}

#[test]
fn std_listeners_and_udp_sockets_are_simulated() {
    run(async || {
        let listener = std::net::TcpListener::bind("127.0.0.1:8080").unwrap();
        echo(TcpListener::from_std(listener).unwrap());
        let conn = TcpStream::connect("127.0.0.1:8080").await.unwrap();
        assert_eq!(round_trip(conn, "std").await, "std");

        let a = UdpSocket::from_std(std::net::UdpSocket::bind("127.0.0.1:0").unwrap()).unwrap();
        let b = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        // A datagram connect goes to the world at once.
        b.connect(a.local_addr().unwrap()).unwrap();
        let b = UdpSocket::from_std(b).unwrap();
        b.send(b"ping".to_vec()).await.0.unwrap();
        let BufResult(res, buf) = a.recv_from(Vec::with_capacity(8)).await;
        assert_eq!(res.unwrap().1, b.local_addr().unwrap());
        assert_eq!(buf, b"ping");
    });
}

#[test]
fn std_connect_reaches_a_simulated_server() {
    run(async || {
        echo(TcpListener::bind("127.0.0.1:80").await.unwrap());
        let conn = std::net::TcpStream::connect("127.0.0.1:80").unwrap();
        let local = conn.local_addr().unwrap();
        assert_eq!(conn.peer_addr().unwrap(), "127.0.0.1:80".parse().unwrap());
        let conn = TcpStream::from_std(conn).unwrap();
        assert_eq!(conn.local_addr().unwrap(), local);
        assert_eq!(round_trip(conn, "from std").await, "from std");
    });
}

#[test]
fn std_connect_across_machines() {
    run(async || {
        let dc = machine::add_datacenter();
        let (server, client) = (machine::add("server", dc), machine::add("client", dc));
        let at = SocketAddr::new(server.ip(), 80);
        process::spawn_on(server, "server", move || async move {
            echo(socket2_listener(SocketAddr::new(server.ip(), 80)));
            std::future::pending::<()>().await;
        });
        compio::time::sleep(Duration::from_millis(1)).await;
        let said = Rc::new(RefCell::new(None));
        let out = said.clone();
        process::spawn_on(client, "client", move || {
            let out = out.clone();
            async move {
                let conn = std::net::TcpStream::connect(at).unwrap();
                assert_eq!(conn.local_addr().unwrap().ip(), client.ip());
                let text = round_trip(TcpStream::from_std(conn).unwrap(), "across").await;
                *out.borrow_mut() = Some(text);
            }
        });
        while said.borrow().is_none() {
            compio::time::sleep(Duration::from_millis(1)).await;
        }
        assert_eq!(said.borrow().as_deref(), Some("across"));
    });
}

#[test]
fn std_connect_to_a_closed_port_is_refused() {
    run(async || {
        let err = std::net::TcpStream::connect("127.0.0.1:9").unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::ConnectionRefused);
    });
}

#[test]
fn std_connect_across_a_partition_times_out_in_virtual_time() {
    for (timeout, waited) in [
        (None, Duration::from_secs(127)),
        (Some(Duration::from_secs(5)), Duration::from_secs(5)),
    ] {
        let mut sim = Builder::new().connect_timeout(timeout).build().unwrap();
        sim.block_on(async move {
            let dc = machine::add_datacenter();
            let (server, client) = (machine::add("server", dc), machine::add("client", dc));
            process::spawn_on(server, "server", move || async move {
                echo(TcpListener::bind((server.ip(), 80)).await.unwrap());
                std::future::pending::<()>().await;
            });
            compio::time::sleep(Duration::from_millis(1)).await;
            net::partition(server, client);
            let done = Rc::new(RefCell::new(None));
            let out = done.clone();
            let at = SocketAddr::new(server.ip(), 80);
            process::spawn_on(client, "client", move || {
                let out = out.clone();
                async move {
                    let start = compio_sim::time::elapsed();
                    let err = std::net::TcpStream::connect(at).unwrap_err();
                    *out.borrow_mut() = Some((err.kind(), compio_sim::time::elapsed() - start));
                }
            });
            while done.borrow().is_none() {
                compio::time::sleep(Duration::from_millis(1)).await;
            }
            let (kind, took) = done.borrow().expect("checked");
            assert_eq!(kind, io::ErrorKind::TimedOut);
            assert!(
                took >= waited && took < waited + Duration::from_secs(1),
                "{took:?}"
            );
        })
        .unwrap();
    }
}

#[test]
fn an_ipv6_wildcard_socket2_listener_takes_ipv4_unless_v6_only() {
    for v6_only in [false, true] {
        run(async move || {
            let dc = machine::add_datacenter();
            let (server, client) = (machine::add("server", dc), machine::add("client", dc));
            process::spawn_on(server, "server", move || async move {
                let socket = Socket::new(Domain::IPV6, Type::STREAM, None).unwrap();
                socket.set_only_v6(v6_only).unwrap();
                socket.set_reuse_address(true).unwrap();
                socket
                    .bind(&"[::]:80".parse::<SocketAddr>().unwrap().into())
                    .unwrap();
                socket.listen(16).unwrap();
                echo(TcpListener::from_std(socket.into()).unwrap());
                std::future::pending::<()>().await;
            });
            compio::time::sleep(Duration::from_millis(1)).await;
            let result = Rc::new(RefCell::new(None));
            let out = result.clone();
            let v4 = SocketAddr::new(server.ip(), 80);
            process::spawn_on(client, "client", move || {
                let out = out.clone();
                async move {
                    let got = match TcpStream::connect(v4).await {
                        Ok(conn) => Ok(round_trip(conn, "v4").await),
                        Err(e) => Err(e.kind()),
                    };
                    *out.borrow_mut() = Some(got);
                }
            });
            while result.borrow().is_none() {
                compio::time::sleep(Duration::from_millis(1)).await;
            }
            let got = result.borrow_mut().take().expect("checked");
            if v6_only {
                assert_eq!(got, Err(io::ErrorKind::ConnectionRefused));
            } else {
                assert_eq!(got, Ok("v4".to_owned()));
            }
        });
    }
}

const LD_B_ABS: u16 = 0x30;
const RET_A: u16 = 0x16;

#[test]
fn a_socket2_udp_group_is_steered_by_its_program() {
    run(async || {
        // Three sockets on one port, built with socket2.
        let mut group = Vec::new();
        for _ in 0..3 {
            let socket = Socket::new(Domain::IPV4, Type::DGRAM, None).unwrap();
            socket.set_reuse_port(true).unwrap();
            socket
                .bind(&"127.0.0.1:443".parse::<SocketAddr>().unwrap().into())
                .unwrap();
            group.push(socket);
        }
        // The program returns the datagram's first byte: the index of the
        // socket that takes it.
        let mut program = [
            libc::sock_filter {
                code: LD_B_ABS,
                jt: 0,
                jf: 0,
                k: 0,
            },
            libc::sock_filter {
                code: RET_A,
                jt: 0,
                jf: 0,
                k: 0,
            },
        ];
        let fprog = libc::sock_fprog {
            len: 2,
            filter: program.as_mut_ptr(),
        };
        // SAFETY: `fprog` points at `program`, which outlives the call.
        let result = unsafe {
            libc::setsockopt(
                group[0].as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_ATTACH_REUSEPORT_CBPF,
                std::ptr::from_ref(&fprog).cast(),
                size_of::<libc::sock_fprog>() as libc::socklen_t,
            )
        };
        assert_eq!(result, 0, "{}", io::Error::last_os_error());
        let group: Vec<UdpSocket> = group
            .into_iter()
            .map(|s| UdpSocket::from_std(s.into()).unwrap())
            .collect();
        let log = Rc::new(RefCell::new(Vec::new()));
        for (i, socket) in group.into_iter().enumerate() {
            let log = log.clone();
            compio::runtime::spawn(async move {
                loop {
                    let BufResult(res, buf) = socket.recv_from(Vec::with_capacity(8)).await;
                    res.unwrap();
                    log.borrow_mut().push((buf[0], i));
                }
            })
            .detach();
        }
        let client = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        for first in [2u8, 0, 1, 1, 2, 0] {
            client
                .send_to(vec![first, 9], "127.0.0.1:443")
                .await
                .0
                .unwrap();
        }
        compio::time::sleep(Duration::from_millis(100)).await;
        let log = log.borrow();
        assert_eq!(log.len(), 6);
        for &(first, taken_by) in log.iter() {
            assert_eq!(usize::from(first), taken_by, "{log:?}");
        }
    });
}

/// The local address of the socket behind fd number `fd`, through libc.
fn name_of(fd: RawFd) -> io::Result<SocketAddr> {
    // SAFETY: the fd stays open while the borrow lives (the process that
    // owns it is still running).
    let fd = unsafe { BorrowedFd::borrow_raw(fd) };
    Ok(SockRef::from(&fd).local_addr()?.as_socket().expect("inet"))
}

#[test]
fn a_socket_made_through_libc_belongs_to_its_process() {
    run(async || {
        let dc = machine::add_datacenter();
        let a = machine::add("a", dc);
        let fd = Rc::new(RefCell::new(None));
        let out = fd.clone();
        process::spawn_on(a, "a", move || {
            let out = out.clone();
            async move {
                let socket = Socket::new(Domain::IPV4, Type::DGRAM, None).unwrap();
                socket.bind(&SocketAddr::new(a.ip(), 53).into()).unwrap();
                // The process sees its own socket.
                assert_eq!(name_of(socket.as_raw_fd()).unwrap().port(), 53);
                *out.borrow_mut() = Some(socket.as_raw_fd());
                std::future::pending::<()>().await;
                drop(socket);
            }
        });
        while fd.borrow().is_none() {
            compio::time::sleep(Duration::from_millis(1)).await;
        }
        // Code outside the process does not.
        let fd = fd.borrow().expect("checked");
        assert_eq!(name_of(fd).unwrap_err().raw_os_error(), Some(libc::EBADF));
        // Nor can it bind or listen on it.
        let other = SocketAddr::new(a.ip(), 54);
        // SAFETY: as in `name_of`.
        let borrowed = unsafe { BorrowedFd::borrow_raw(fd) };
        let err = SockRef::from(&borrowed).bind(&other.into()).unwrap_err();
        assert_eq!(err.raw_os_error(), Some(libc::EBADF));
    });
}

#[test]
fn a_socket_the_world_does_not_model_is_an_escape() {
    let mut error = None;
    let result = sim(0).block_on(async {
        error = Socket::new(Domain::from(libc::AF_NETLINK), Type::RAW, None).err();
    });
    match result {
        Err(Error::Escape(escape)) => assert_eq!(escape.call, "socket"),
        other => panic!("expected an escape, got {other:?}"),
    }
    assert_eq!(error.unwrap().raw_os_error(), Some(libc::EPERM));
}

/// Whether `fd` is a kernel socket.
fn is_kernel_socket(fd: &impl AsRawFd) -> bool {
    let mut stat = std::mem::MaybeUninit::<libc::stat>::uninit();
    // SAFETY: `fstat` only writes `stat`.
    assert_eq!(unsafe { libc::fstat(fd.as_raw_fd(), stat.as_mut_ptr()) }, 0);
    // SAFETY: `fstat` succeeded.
    let stat = unsafe { stat.assume_init() };
    stat.st_mode & libc::S_IFMT == libc::S_IFSOCK
}

#[test]
#[allow(
    clippy::disallowed_methods,
    reason = "checks that another thread makes real sockets while a simulation is alive"
)]
fn outside_a_simulation_socket2_makes_real_sockets() {
    let real = || {
        let socket = Socket::new(Domain::IPV4, Type::STREAM, None).unwrap();
        socket.set_reuse_address(true).unwrap();
        socket
            .bind(&"127.0.0.1:0".parse::<SocketAddr>().unwrap().into())
            .unwrap();
        socket.listen(8).unwrap();
        assert!(is_kernel_socket(&socket));
        let addr = socket.local_addr().unwrap().as_socket().unwrap();
        let conn = std::net::TcpStream::connect(addr).unwrap();
        assert!(is_kernel_socket(&conn));
    };
    real();
    let mut sim = sim(0);
    sim.block_on(async {
        let inside = Socket::new(Domain::IPV4, Type::STREAM, None).unwrap();
        assert!(!is_kernel_socket(&inside));
    })
    .unwrap();
    // After a simulation, on the same thread, and on another thread while
    // one is alive.
    real();
    std::thread::spawn(real).join().unwrap();
}

/// A compio server that answers each connection's first message with
/// `reply`, then reads to the end and counts the bytes.
fn answer_with(reply: &'static [u8]) -> Rc<RefCell<Option<usize>>> {
    let total = Rc::new(RefCell::new(None));
    let out = total.clone();
    compio::runtime::spawn(async move {
        let listener = TcpListener::bind("127.0.0.1:80").await.unwrap();
        let (mut conn, _) = listener.accept().await.unwrap();
        let BufResult(res, _) = conn.read(Vec::with_capacity(64)).await;
        let n = res.unwrap();
        conn.write_all(reply.to_vec()).await.unwrap();
        let BufResult(res, rest) = conn.read_to_end(Vec::new()).await;
        res.unwrap();
        *out.borrow_mut() = Some(n + rest.len());
    })
    .detach();
    total
}

#[test]
fn std_reads_and_writes_on_a_simulated_stream_are_served() {
    use std::io::{IoSlice, Read, Write};
    run(async || {
        let total = answer_with(b"pong");
        compio::time::sleep(Duration::from_millis(1)).await;
        let mut conn = std::net::TcpStream::connect("127.0.0.1:80").unwrap();
        // `write` goes out through `send`, `write_vectored` through `writev`.
        conn.write_all(b"ping").unwrap();
        // Let the server task run and answer: a blocking read waits only for
        // packets already on the network, never for a task.
        compio::time::sleep(Duration::from_millis(10)).await;
        let mut reply = [0; 4];
        conn.read_exact(&mut reply).unwrap();
        assert_eq!(&reply, b"pong");
        let n = conn
            .write_vectored(&[IoSlice::new(b"ab"), IoSlice::new(b"cd")])
            .unwrap();
        assert_eq!(n, 4);
        // `shutdown` ends the server's read.
        conn.shutdown(std::net::Shutdown::Write).unwrap();
        while total.borrow().is_none() {
            compio::time::sleep(Duration::from_millis(1)).await;
        }
        assert_eq!(*total.borrow(), Some(8));
    });
}

#[test]
fn a_std_read_that_would_wait_for_a_task_is_an_escape() {
    use std::io::Read;
    let mut error = None;
    let result = sim(5).block_on(async {
        let _total = answer_with(b"late");
        compio::time::sleep(Duration::from_millis(1)).await;
        let mut conn = std::net::TcpStream::connect("127.0.0.1:80").unwrap();
        // Nothing is on the network: only the server task could send, and
        // it cannot run while this thread blocks.
        error = conn.read(&mut [0; 4]).err();
    });
    match result {
        Err(Error::Escape(escape)) => {
            assert_eq!(escape.call, "recv");
            assert!(escape.detail.contains("from_std"), "{escape}");
        }
        other => panic!("expected an escape, got {other:?}"),
    }
    assert_eq!(error.unwrap().raw_os_error(), Some(libc::EPERM));
}

#[test]
fn a_recv_with_msg_dontwait_fails_with_eagain() {
    run(async || {
        let _total = answer_with(b"late");
        compio::time::sleep(Duration::from_millis(1)).await;
        let conn = std::net::TcpStream::connect("127.0.0.1:80").unwrap();
        let mut buf = [0u8; 4];
        // SAFETY: a valid fd and buffer.
        let n = unsafe {
            libc::recv(
                conn.as_raw_fd(),
                buf.as_mut_ptr().cast(),
                buf.len(),
                libc::MSG_DONTWAIT,
            )
        };
        assert_eq!(n, -1);
        assert_eq!(
            io::Error::last_os_error().raw_os_error(),
            Some(libc::EAGAIN)
        );
    });
}

#[test]
fn a_std_accept_that_would_wait_for_a_task_is_an_escape() {
    let mut error = None;
    let result = sim(0).block_on(async {
        let listener = std::net::TcpListener::bind("127.0.0.1:80").unwrap();
        error = listener.accept().err();
    });
    match result {
        Err(Error::Escape(escape)) => {
            assert_eq!(escape.call, "accept");
            assert!(escape.detail.contains("from_std"), "{escape}");
        }
        other => panic!("expected an escape, got {other:?}"),
    }
    assert_eq!(error.unwrap().raw_os_error(), Some(libc::EPERM));
}

/// The status flags (`F_GETFL`) and fd flags (`F_GETFD`) of `fd`.
fn fd_flags(fd: &impl AsRawFd) -> (i32, i32) {
    // SAFETY: `F_GETFL` and `F_GETFD` take no argument and only read flags.
    unsafe {
        (
            libc::fcntl(fd.as_raw_fd(), libc::F_GETFL),
            libc::fcntl(fd.as_raw_fd(), libc::F_GETFD),
        )
    }
}

#[compio_sim::test]
async fn a_std_accept_takes_a_queued_std_connection() {
    use std::io::{Read, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let mut client = std::net::TcpStream::connect(addr).unwrap();
    let (mut server, from) = listener.accept().unwrap();
    assert_eq!(from, client.local_addr().unwrap());
    assert_eq!(server.local_addr().unwrap(), addr);
    assert_eq!(server.peer_addr().unwrap(), from);
    // std accepts with SOCK_CLOEXEC, and the new socket blocks.
    let (status, fd) = fd_flags(&server);
    assert_eq!(status & libc::O_NONBLOCK, 0);
    assert_ne!(fd & libc::FD_CLOEXEC, 0);
    client.write_all(b"ping").unwrap();
    let mut got = [0; 4];
    server.read_exact(&mut got).unwrap();
    assert_eq!(&got, b"ping");
}

#[compio_sim::test]
async fn a_std_accept_waits_for_a_compio_connect_on_the_network() {
    let dc = machine::add_datacenter();
    let (server, client) = (machine::add("server", dc), machine::add("client", dc));
    net::add_latency(server, client, Duration::from_millis(5));
    let at = SocketAddr::new(server.ip(), 80);
    let said = Rc::new(RefCell::new(None));
    let out = said.clone();
    process::spawn_on(server, "server", move || {
        let out = out.clone();
        async move {
            let listener = std::net::TcpListener::bind(at).unwrap();
            // The client's SYN leaves at 1 ms and lands at 6 ms or later:
            // the accept blocks until it lands, with no other task running.
            compio::time::sleep(Duration::from_millis(2)).await;
            let before = compio_sim::time::elapsed();
            let (conn, from) = listener.accept().unwrap();
            assert!(compio_sim::time::elapsed() > before, "the accept waited");
            assert_eq!(from.ip(), client.ip());
            let mut conn = TcpStream::from_std(conn).unwrap();
            let BufResult(res, buf) = conn.read_exact(vec![0; 5]).await;
            res.unwrap();
            *out.borrow_mut() = Some(buf);
        }
    });
    compio::time::sleep(Duration::from_millis(1)).await;
    process::spawn_on(client, "client", move || async move {
        let mut conn = TcpStream::connect(at).await.unwrap();
        conn.write_all(b"hello".to_vec()).await.0.unwrap();
        std::future::pending::<()>().await;
    });
    while said.borrow().is_none() {
        compio::time::sleep(Duration::from_millis(1)).await;
    }
    assert_eq!(said.borrow().as_deref(), Some(&b"hello"[..]));
}

#[compio_sim::test]
async fn a_non_blocking_std_accept_with_nothing_queued_fails_with_would_block() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let err = listener.accept().unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::WouldBlock);
    let addr = listener.local_addr().unwrap();
    let _client = std::net::TcpStream::connect(addr).unwrap();
    let (server, _) = listener.accept().unwrap();
    // std's accept asks for no SOCK_NONBLOCK: the new socket blocks.
    assert_eq!(fd_flags(&server).0 & libc::O_NONBLOCK, 0);
}

#[compio_sim::test]
async fn accept4_sets_the_new_sockets_flags() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let _a = std::net::TcpStream::connect(addr).unwrap();
    let _b = std::net::TcpStream::connect(addr).unwrap();
    let take = |flags| {
        // SAFETY: a null address is allowed; the result is a new fd or -1.
        let fd = unsafe {
            libc::accept4(
                listener.as_raw_fd(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                flags,
            )
        };
        assert!(fd >= 0, "accept4: {}", io::Error::last_os_error());
        // SAFETY: accept4 returned a new fd that nothing else owns.
        unsafe { OwnedFd::from_raw_fd(fd) }
    };
    let (status, fd) = fd_flags(&take(libc::SOCK_NONBLOCK));
    assert_ne!(status & libc::O_NONBLOCK, 0);
    assert_eq!(fd & libc::FD_CLOEXEC, 0);
    let (status, fd) = fd_flags(&take(libc::SOCK_CLOEXEC));
    assert_eq!(status & libc::O_NONBLOCK, 0);
    assert_ne!(fd & libc::FD_CLOEXEC, 0);
}

#[test]
fn std_udp_send_to_and_recv_from_are_served() {
    run(async || {
        let a = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let b = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let b_addr = b.local_addr().unwrap();
        assert_eq!(b.send_to(b"hi", a.local_addr().unwrap()).unwrap(), 2);
        let BufResult(res, buf) = a.recv_from(Vec::with_capacity(8)).await;
        assert_eq!(res.unwrap(), (2, b_addr));
        assert_eq!(buf, b"hi");
        a.send_to(b"back".to_vec(), b_addr).await.0.unwrap();
        let mut got = [0; 8];
        let (n, from) = b.recv_from(&mut got).unwrap();
        assert_eq!((&got[..n], from), (&b"back"[..], a.local_addr().unwrap()));
    });
}

/// A listener built with socket2 the way servers build theirs, adopted by
/// compio.
fn adopted_listener(addr: SocketAddr) -> io::Result<TcpListener> {
    let socket = Socket::new(Domain::for_address(addr), Type::STREAM, None)?;
    socket.set_reuse_address(true)?;
    socket.bind(&addr.into())?;
    socket.listen(128)?;
    TcpListener::from_std(socket.into())
}

/// A stop signal for [`serve_until`]: a flag, and the waker of the task that
/// waits for it.
#[derive(Default)]
struct Stop {
    stopped: std::cell::Cell<bool>,
    waker: RefCell<Option<std::task::Waker>>,
}

impl Stop {
    fn stop(&self) {
        self.stopped.set(true);
        if let Some(waker) = self.waker.borrow_mut().take() {
            waker.wake();
        }
    }
}

/// Serves `listener` on a task of its own until `stop` is set, with an
/// accept always in flight, as a server's accept loop does. Once stopped,
/// the task drops the pending accept and then the listener, and ends.
fn serve_until(listener: TcpListener, stop: Rc<Stop>) -> compio::runtime::JoinHandle<()> {
    compio::runtime::spawn(async move {
        {
            let accept = listener.accept();
            let mut accept = std::pin::pin!(accept);
            std::future::poll_fn(|cx| {
                if stop.stopped.get() {
                    return std::task::Poll::Ready(());
                }
                if accept.as_mut().poll(cx).is_ready() {
                    // No client connects in this test.
                    unreachable!("an accept completed");
                }
                *stop.waker.borrow_mut() = Some(cx.waker().clone());
                std::task::Poll::Pending
            })
            .await;
            // The pending accept is dropped here, which cancels it.
        }
        drop(listener);
    })
}

#[compio_sim::test]
async fn stopping_a_server_with_an_accept_in_flight_frees_its_address_at_once() {
    let mut addr: SocketAddr = "127.0.0.1:0".parse().unwrap();
    for cycle in 0..100 {
        let listener = adopted_listener(addr)
            .unwrap_or_else(|e| panic!("cycle {cycle}: binding {addr} failed: {e}"));
        addr = listener.local_addr().unwrap();
        let stop = Rc::new(Stop::default());
        let server = serve_until(listener, stop.clone());
        // Let the server start its accept.
        compio::time::sleep(Duration::from_millis(1)).await;
        let stopped_at = compio_sim::time::elapsed();
        stop.stop();
        server.await.unwrap();
        // Linux frees a listener's address inside close(2), however its
        // accept was waiting; no time passes before the next bind.
        assert_eq!(compio_sim::time::elapsed(), stopped_at, "cycle {cycle}");
    }
}

/// stdio on a simulated socket would check its mode and do its I/O through
/// calls the simulation never sees, on the placeholder: `fdopen` on one is
/// an escape (it failed with `EINVAL` for writing, unreported).
#[test]
fn fdopen_on_a_simulated_socket_is_an_escape() {
    let mut stream = std::ptr::null_mut();
    let mut errno = None;
    let result = sim(0).block_on(async {
        let listener = std::net::TcpListener::bind("127.0.0.1:80").unwrap();
        let conn = std::net::TcpStream::connect("127.0.0.1:80").unwrap();
        drop(listener);
        // SAFETY: a dup of an open fd, and a C string.
        stream = unsafe { libc::fdopen(libc::dup(conn.as_raw_fd()), c"w".as_ptr()) };
        errno = std::io::Error::last_os_error().raw_os_error();
    });
    match result {
        Err(Error::Escape(escape)) => assert_eq!(escape.call, "fdopen"),
        other => panic!("expected an escape, got {other:?}"),
    }
    assert!(stream.is_null());
    assert_eq!(errno, Some(libc::EPERM));
}
