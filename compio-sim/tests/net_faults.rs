//! Network faults, with `--cfg compio_sim`: partitions, clogs, latency,
//! resets and datagram duplication and reordering.
#![cfg(all(compio_sim, target_os = "linux"))]

use std::cell::Cell;
use std::io;
use std::net::SocketAddr;
use std::rc::Rc;
use std::time::Duration;

use compio::BufResult;
use compio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use compio::net::{TcpListener, TcpStream, UdpSocket};
use compio::time::{sleep, timeout};
use compio_sim::machine::Machine;
use compio_sim::net::{self, Group};
use compio_sim::{Builder, Sim, machine, process, time};

fn sim(seed: u64) -> Sim {
    Builder::new().seed(seed).build().unwrap()
}

/// A machine named `echo` that echoes every TCP connection on port 80 once
/// the client shuts down its write half, and every datagram on port 53.
async fn echo_machine() -> Machine {
    let dc = machine::add_datacenter();
    let m = machine::add("echo", dc);
    process::spawn_on(m, "echo", || async {
        let udp = UdpSocket::bind("0.0.0.0:53").await.unwrap();
        compio::runtime::spawn(async move {
            loop {
                let BufResult(res, buf) = udp.recv_from(Vec::with_capacity(64)).await;
                let (_, from) = res.unwrap();
                udp.send_to(buf, from).await.unwrap();
            }
        })
        .detach();
        let listener = TcpListener::bind("0.0.0.0:80").await.unwrap();
        loop {
            let (mut conn, _) = listener.accept().await.unwrap();
            compio::runtime::spawn(async move {
                let BufResult(Ok(_), buf) = conn.read_to_end(Vec::new()).await else {
                    return;
                };
                let _ = conn.write_all(buf).await;
            })
            .detach();
        }
    });
    sleep(Duration::from_millis(1)).await;
    m
}

async fn echo_tcp(data: &'static [u8]) -> Vec<u8> {
    let mut conn = TcpStream::connect("echo:80").await.unwrap();
    conn.write_all(data).await.unwrap();
    conn.shutdown().await.unwrap();
    conn.read_to_end(Vec::new()).await.unwrap().1
}

#[test]
fn a_partition_holds_tcp_until_it_heals() {
    for seed in 0..4 {
        sim(seed)
            .block_on(async {
                let m = echo_machine().await;
                let mut conn = TcpStream::connect("echo:80").await.unwrap();
                net::partition(Group::outside(), m);
                conn.write_all(b"hello ").await.unwrap();
                conn.write_all(b"world").await.unwrap();
                conn.shutdown().await.unwrap();
                let waited = timeout(Duration::from_secs(30), sleep(Duration::from_secs(60))).await;
                assert!(waited.is_err());
                let start = time::elapsed();
                net::heal(m, Group::outside());
                let (_, reply) = conn.read_to_end(Vec::new()).await.unwrap();
                assert_eq!(reply, b"hello world");
                assert!(time::elapsed() > start);

                // A connect waits for the heal too.
                net::partition(m, Group::outside());
                let connect = timeout(Duration::from_secs(10), echo_tcp(b"x")).await;
                assert!(connect.is_err(), "connected across a partition");
                net::heal_all();
                assert_eq!(echo_tcp(b"again").await, b"again");
            })
            .unwrap();
    }
}

#[test]
fn a_oneway_partition_drops_datagrams_one_way() {
    sim(0)
        .block_on(async {
            let m = echo_machine().await;
            let to = SocketAddr::new(m.ip(), 53);
            let socket = UdpSocket::bind("0.0.0.0:0").await.unwrap();
            // Requests reach the machine; its replies are lost.
            net::partition_oneway(m, Group::outside());
            socket.send_to(b"ping".to_vec(), to).await.unwrap();
            let recv = socket.recv_from(Vec::with_capacity(8));
            assert!(timeout(Duration::from_secs(1), recv).await.is_err());
            net::heal_all();
            socket.send_to(b"ping".to_vec(), to).await.unwrap();
            let BufResult(res, buf) = socket.recv_from(Vec::with_capacity(8)).await;
            assert_eq!((res.unwrap().1, &buf[..]), (to, &b"ping"[..]));

            // The other way, requests are lost.
            net::partition_oneway(Group::outside(), m);
            socket.send_to(b"lost".to_vec(), to).await.unwrap();
            net::heal_all();
            let recv = socket.recv_from(Vec::with_capacity(8));
            assert!(timeout(Duration::from_secs(1), recv).await.is_err());
        })
        .unwrap();
}

#[test]
fn a_clog_delays_delivery_until_it_ends() {
    sim(0)
        .block_on(async {
            let m = echo_machine().await;
            let start = time::elapsed();
            assert_eq!(echo_tcp(b"fast").await, b"fast");
            assert!(time::elapsed() - start < Duration::from_millis(100));

            net::clog(Group::outside(), m, Duration::from_secs(10));
            let start = time::elapsed();
            assert_eq!(echo_tcp(b"slow").await, b"slow");
            assert!(time::elapsed() - start >= Duration::from_secs(10));
        })
        .unwrap();
}

#[test]
fn added_latency_slows_every_packet() {
    sim(0)
        .block_on(async {
            let m = echo_machine().await;
            net::add_latency(m, Group::outside(), Duration::from_secs(1));
            let start = time::elapsed();
            assert_eq!(echo_tcp(b"slow").await, b"slow");
            // A handshake, the data and the reply cross the link at least
            // four times.
            assert!(time::elapsed() - start >= Duration::from_secs(4));
            net::add_latency(m, Group::outside(), Duration::ZERO);
            let start = time::elapsed();
            echo_tcp(b"fast").await;
            assert!(time::elapsed() - start < Duration::from_millis(100));
        })
        .unwrap();
}

#[test]
fn a_reset_fails_both_ends() {
    sim(0)
        .block_on(async {
            let dc = machine::add_datacenter();
            let m = machine::add("server", dc);
            let server_saw = Rc::new(Cell::new(None));
            let saw = server_saw.clone();
            process::spawn_on(m, "server", move || {
                let saw = saw.clone();
                async move {
                    let listener = TcpListener::bind("0.0.0.0:80").await.unwrap();
                    let (mut conn, _) = listener.accept().await.unwrap();
                    let BufResult(res, _) = conn.read_to_end(Vec::new()).await;
                    saw.set(Some(res.unwrap_err().kind()));
                }
            });
            sleep(Duration::from_millis(1)).await;
            let mut conn = TcpStream::connect("server:80").await.unwrap();
            conn.write_all(b"unread").await.unwrap();
            sleep(Duration::from_millis(100)).await;
            net::reset(m, Group::outside());
            let BufResult(res, _) = conn.read_to_end(Vec::new()).await;
            assert_eq!(res.unwrap_err().kind(), io::ErrorKind::ConnectionReset);
            sleep(Duration::from_millis(1)).await;
            assert_eq!(server_saw.get(), Some(io::ErrorKind::ConnectionReset));
        })
        .unwrap();
}

#[test]
fn a_reset_gives_back_a_picked_port() {
    sim(0)
        .block_on(async {
            let dc = machine::add_datacenter();
            let m = machine::add("server", dc);
            process::spawn_on(m, "server", || async {
                let listener = TcpListener::bind("0.0.0.0:80").await.unwrap();
                let _conn = listener.accept().await.unwrap();
                sleep(Duration::from_secs(10)).await;
            });
            sleep(Duration::from_millis(1)).await;
            let conn = TcpStream::connect("server:80").await.unwrap();
            let picked = conn.local_addr().unwrap();
            net::reset(m, Group::outside());
            // As after an RST that arrives, the name stays but the port is
            // free for another socket.
            assert_eq!(conn.local_addr().unwrap(), picked);
            TcpListener::bind(picked).await.unwrap();
        })
        .unwrap();
}

#[test]
fn datagrams_can_be_duplicated() {
    sim(0)
        .block_on(async {
            let dc = machine::add_datacenter();
            let m = machine::add("m", dc);
            let got = Rc::new(Cell::new(0));
            let counter = got.clone();
            process::spawn_on(m, "sink", move || {
                let got = counter.clone();
                async move {
                    let socket = UdpSocket::bind("0.0.0.0:53").await.unwrap();
                    loop {
                        let BufResult(res, _) = socket.recv_from(Vec::with_capacity(8)).await;
                        res.unwrap();
                        got.set(got.get() + 1);
                    }
                }
            });
            sleep(Duration::from_millis(1)).await;
            let socket = UdpSocket::bind("0.0.0.0:0").await.unwrap();
            net::set_udp_duplication(1.0);
            socket
                .send_to(b"twice".to_vec(), SocketAddr::new(m.ip(), 53))
                .await
                .unwrap();
            sleep(Duration::from_secs(1)).await;
            assert_eq!(got.get(), 2);
        })
        .unwrap();
}

#[test]
fn datagrams_can_be_reordered() {
    let mut reordered = false;
    for seed in 0..8 {
        reordered |= sim(seed)
            .block_on(async {
                let m = echo_machine().await;
                let socket = UdpSocket::bind("0.0.0.0:0").await.unwrap();
                net::set_udp_reordering(0.5);
                let to = SocketAddr::new(m.ip(), 53);
                for i in 0..20u8 {
                    socket.send_to(vec![i], to).await.unwrap();
                }
                let mut order = Vec::new();
                for _ in 0..20 {
                    let BufResult(res, buf) = socket.recv_from(Vec::with_capacity(1)).await;
                    res.unwrap();
                    order.push(buf[0]);
                }
                let mut sorted = order.clone();
                sorted.sort();
                assert_eq!(sorted, (0..20).collect::<Vec<_>>(), "a datagram was lost");
                order != sorted
            })
            .unwrap();
    }
    assert!(reordered, "no seed reordered a datagram");
}

#[test]
fn a_connect_across_a_partition_times_out_when_configured() {
    for seed in 0..4 {
        let mut sim = Builder::new()
            .seed(seed)
            .connect_timeout(Some(Duration::from_secs(20)))
            .build()
            .unwrap();
        sim.block_on(async {
            let m = echo_machine().await;
            // A connect that completes leaves no timeout behind.
            assert_eq!(echo_tcp(b"before").await, b"before");

            net::partition(Group::outside(), m);
            let start = time::elapsed();
            let err = TcpStream::connect("echo:80").await.unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::TimedOut);
            assert_eq!(time::elapsed() - start, Duration::from_secs(20));

            // The held SYN reaches the server after the heal; its answer is
            // refused, and new connects work.
            net::heal_all();
            assert_eq!(echo_tcp(b"after").await, b"after");
        })
        .unwrap();
        // Nothing is left to wait for: the deadlock shows at once, without a
        // stale timeout moving the clock.
        let before = sim.elapsed();
        let stuck = sim.block_on(std::future::pending::<()>());
        assert!(matches!(stuck, Err(compio_sim::Error::Deadlock { .. })));
        assert!(
            sim.elapsed() - before < Duration::from_secs(1),
            "{:?}",
            sim.elapsed() - before
        );
    }
}

#[test]
fn a_shutdown_aborts_a_connect_waiting_for_its_handshake() {
    sim(0)
        .block_on(async {
            let dc = machine::add_datacenter();
            let m = machine::add("server", dc);
            process::spawn_on(m, "server", || async {
                let listener = TcpListener::bind("0.0.0.0:80").await.unwrap();
                let _conn = listener.accept().await;
                std::future::pending::<()>().await;
            });
            sleep(Duration::from_millis(1)).await;
            // The SYN is held, so the connect waits in SYN-SENT.
            net::partition(m, Group::outside());
            let socket = compio::net::TcpSocket::new_v4().await.unwrap();
            let fd = std::os::fd::AsRawFd::as_raw_fd(&socket);
            let to = SocketAddr::new(m.ip(), 80);
            let connect = compio::runtime::spawn(async move { socket.connect(to).await.map(drop) });
            sleep(Duration::from_millis(100)).await;
            // SAFETY: the connecting task keeps the socket open.
            #[allow(unsafe_code)]
            let fd = unsafe { std::os::fd::BorrowedFd::borrow_raw(fd) };
            // As on Linux, the shutdown succeeds, in any direction, and
            // aborts the connect.
            socket2::SockRef::from(&fd)
                .shutdown(std::net::Shutdown::Write)
                .unwrap();
            let err = timeout(Duration::from_secs(1), connect)
                .await
                .unwrap()
                .unwrap()
                .unwrap_err();
            assert_eq!(err.raw_os_error(), Some(libc::ECONNRESET));
        })
        .unwrap();
}

/// The RST that answers data sent to a closed socket travels behind what
/// that socket sent before it: here the server's reply and FIN, slowed by
/// latency added while they were sent. The client reads the reply, then
/// the end, as on Linux, which would take an RST ahead of them as out of
/// its window and answer with a challenge ACK (RFC 5961).
#[test]
fn a_reset_from_a_closed_socket_does_not_overtake_its_fin() {
    sim(0)
        .block_on(async {
            let dc = machine::add_datacenter();
            let m = machine::add("server", dc);
            process::spawn_on(m, "server", || async {
                let listener = TcpListener::bind("0.0.0.0:80").await.unwrap();
                let (mut conn, _) = listener.accept().await.unwrap();
                let BufResult(res, _) = conn.read_exact(vec![0u8; 5]).await;
                res.unwrap();
                // A slow link while the reply and the FIN go out.
                net::add_latency(
                    Group::outside(),
                    machine::current().unwrap(),
                    Duration::from_millis(500),
                );
                conn.write_all(b"reply").await.unwrap();
                drop(conn);
            });
            sleep(Duration::from_millis(1)).await;
            let mut conn = TcpStream::connect("server:80").await.unwrap();
            conn.write_all(b"hello").await.unwrap();
            sleep(Duration::from_millis(10)).await;
            // The link is fast again; the server's socket is closed. Data
            // sent now reaches it long before its reply and FIN reach us.
            net::add_latency(Group::outside(), m, Duration::ZERO);
            conn.write_all(b"more").await.unwrap();
            sleep(Duration::from_millis(50)).await;
            let BufResult(res, buf) = conn.read_to_end(Vec::new()).await;
            assert_eq!(res.unwrap(), 5, "the reply, then the end");
            assert_eq!(buf, b"reply");
        })
        .unwrap();
}

/// A server that replies and closes while it cannot reach the client: the
/// partition, one way, holds its reply and FIN, the client's data still
/// reaches the closed socket, and the RST that answers waits behind them.
/// `fault` cuts the link from the server to the client; `heal` restores it.
fn reply_and_close_through(fault: fn(Machine), heal: fn(Machine)) {
    sim(0)
        .block_on(async move {
            let dc = machine::add_datacenter();
            let m = machine::add("server", dc);
            let replied = Rc::new(Cell::new(false));
            let r = replied.clone();
            process::spawn_on(m, "server", move || {
                let r = r.clone();
                async move {
                    let listener = TcpListener::bind("0.0.0.0:80").await.unwrap();
                    let (mut conn, _) = listener.accept().await.unwrap();
                    let BufResult(res, _) = conn.read_exact(vec![0u8; 5]).await;
                    res.unwrap();
                    fault(machine::current().unwrap());
                    conn.write_all(b"reply").await.unwrap();
                    drop(conn);
                    r.set(true);
                }
            });
            sleep(Duration::from_millis(1)).await;
            let mut conn = TcpStream::connect("server:80").await.unwrap();
            conn.write_all(b"hello").await.unwrap();
            while !replied.get() {
                sleep(Duration::from_millis(1)).await;
            }
            sleep(Duration::from_millis(10)).await;
            // Reaches the closed socket, which answers with a RST.
            conn.write_all(b"more").await.unwrap();
            sleep(Duration::from_millis(100)).await;
            heal(m);
            let start = time::elapsed();
            let read = timeout(Duration::from_secs(5), conn.read_to_end(Vec::new())).await;
            let BufResult(res, buf) =
                read.expect("the reply and the end arrive soon after the heal");
            assert_eq!(res.unwrap(), 5, "the reply, then the end");
            assert_eq!(buf, b"reply");
            assert!(time::elapsed() - start < Duration::from_secs(1));
        })
        .unwrap();
}

#[test]
fn a_reset_from_a_closed_socket_waits_behind_a_partitioned_fin() {
    reply_and_close_through(
        |m| net::partition_oneway(m, Group::outside()),
        |_| net::heal_all(),
    );
}

#[test]
fn a_reset_from_a_closed_socket_waits_behind_a_clogged_fin() {
    // The clog holds both ways for 300 ms; it ends on its own.
    reply_and_close_through(
        |m| net::clog(m, Group::outside(), Duration::from_millis(300)),
        |_| {},
    );
}

/// A SYN-ACK that reaches a client which gave up its connect is answered
/// with a RST from the client's machine, over the link: with 500 ms each
/// way, the SYN, the SYN-ACK and the RST cross it in turn, so the server's
/// accepted connection is reset after 1.5 s, not as soon as it is queued.
#[test]
fn a_syn_ack_to_a_client_that_gave_up_is_reset_over_the_link() {
    sim(0)
        .block_on(async {
            let dc = machine::add_datacenter();
            let m = machine::add("server", dc);
            let reset_at = Rc::new(Cell::new(None));
            let at = reset_at.clone();
            process::spawn_on(m, "server", move || {
                let at = at.clone();
                async move {
                    let listener = TcpListener::bind("0.0.0.0:80").await.unwrap();
                    let (mut conn, _) = listener.accept().await.unwrap();
                    let BufResult(res, _) = conn.read_to_end(Vec::new()).await;
                    assert_eq!(res.unwrap_err().kind(), io::ErrorKind::ConnectionReset);
                    at.set(Some(time::elapsed()));
                }
            });
            sleep(Duration::from_millis(1)).await;
            net::add_latency(m, Group::outside(), Duration::from_millis(500));
            let start = time::elapsed();
            let gave_up =
                timeout(Duration::from_millis(100), TcpStream::connect("server:80")).await;
            assert!(gave_up.is_err());
            sleep(Duration::from_secs(3)).await;
            let reset = reset_at.get().expect("the server's connection is reset") - start;
            assert!(
                reset >= Duration::from_millis(1400),
                "reset after {reset:?}"
            );
        })
        .unwrap();
}

/// A connection reset at both ends, then closed by one before the other
/// read: the closed socket was already closed on Linux and sends nothing,
/// so the other still reads its reset. With `kill`, its process dies
/// instead, which closes its sockets.
fn reset_then_close(kill: bool) {
    sim(0)
        .block_on(async move {
            let dc = machine::add_datacenter();
            let m = machine::add("server", dc);
            let read = Rc::new(Cell::new(None));
            let r = read.clone();
            process::spawn_on(m, "server", move || {
                let r = r.clone();
                async move {
                    let listener = TcpListener::bind("0.0.0.0:80").await.unwrap();
                    let (mut conn, _) = listener.accept().await.unwrap();
                    // Wait past the reset and the client's close.
                    sleep(Duration::from_millis(200)).await;
                    let BufResult(res, _) = conn.read(Vec::with_capacity(8)).await;
                    r.set(Some(res.map_err(|e| e.kind())));
                }
            });
            sleep(Duration::from_millis(1)).await;
            let client_machine = machine::add("client", dc);
            let done = Rc::new(Cell::new(false));
            let d = done.clone();
            let client = process::spawn_on(client_machine, "client", move || {
                let d = d.clone();
                async move {
                    let conn = TcpStream::connect("server:80").await.unwrap();
                    sleep(Duration::from_millis(50)).await;
                    // Reset by now; close it before the server reads.
                    drop(conn);
                    d.set(true);
                    std::future::pending::<()>().await;
                }
            });
            sleep(Duration::from_millis(20)).await;
            net::reset(m, client_machine);
            if kill {
                process::kill(client);
            }
            sleep(Duration::from_millis(500)).await;
            assert_eq!(
                read.get(),
                Some(Err(io::ErrorKind::ConnectionReset)),
                "the server reads its reset, not a FIN"
            );
        })
        .unwrap();
}

#[test]
fn a_reset_socket_sends_no_fin_when_it_closes() {
    reset_then_close(false);
}

#[test]
fn a_reset_socket_sends_no_fin_when_its_process_dies() {
    reset_then_close(true);
}

/// A FIN still on its way when the connection is reset arrives at a socket
/// Linux has closed already: it is dropped, and the read reports the reset.
#[test]
fn a_fin_in_flight_when_a_reset_hits_is_dropped() {
    sim(0)
        .block_on(async {
            let dc = machine::add_datacenter();
            let m = machine::add("server", dc);
            let read = Rc::new(Cell::new(None));
            let r = read.clone();
            process::spawn_on(m, "server", move || {
                let r = r.clone();
                async move {
                    let listener = TcpListener::bind("0.0.0.0:80").await.unwrap();
                    let (mut conn, _) = listener.accept().await.unwrap();
                    sleep(Duration::from_secs(2)).await;
                    let BufResult(res, _) = conn.read(Vec::with_capacity(8)).await;
                    r.set(Some(res.map_err(|e| e.kind())));
                }
            });
            sleep(Duration::from_millis(1)).await;
            let mut conn = TcpStream::connect("server:80").await.unwrap();
            net::add_latency(m, Group::outside(), Duration::from_millis(500));
            conn.shutdown().await.unwrap();
            // The FIN is on its way for 500 ms; the reset hits now.
            sleep(Duration::from_millis(10)).await;
            net::reset(m, Group::outside());
            sleep(Duration::from_secs(3)).await;
            assert_eq!(
                read.get(),
                Some(Err(io::ErrorKind::ConnectionReset)),
                "the reset, not the FIN behind it"
            );
        })
        .unwrap();
}

/// Data sent to a socket that is gone and holds no TIME_WAIT (it aborted
/// with `SO_LINGER` zero) still crosses the link: a partition holds it,
/// and the RST it draws, so the client learns of the reset only once the
/// partition heals, as on Linux.
#[test]
fn data_to_a_gone_socket_crosses_the_link() {
    sim(0)
        .block_on(async {
            let dc = machine::add_datacenter();
            let m = machine::add("server", dc);
            process::spawn_on(m, "server", || async {
                let listener = TcpListener::bind("0.0.0.0:80").await.unwrap();
                let (conn, _) = listener.accept().await.unwrap();
                sleep(Duration::from_millis(20)).await;
                // An abortive close: an RST, and no TIME_WAIT.
                socket2::SockRef::from(&conn)
                    .set_linger(Some(Duration::ZERO))
                    .unwrap();
                drop(conn);
                std::future::pending::<()>().await;
            });
            sleep(Duration::from_millis(1)).await;
            let mut conn = TcpStream::connect("server:80").await.unwrap();
            sleep(Duration::from_millis(10)).await;
            // Cut before the server aborts: its RST is held.
            net::partition(m, Group::outside());
            sleep(Duration::from_millis(50)).await;
            // Held by the partition too: the client hears nothing.
            conn.write_all(b"more").await.unwrap();
            let heard = timeout(Duration::from_secs(1), conn.read(Vec::with_capacity(8))).await;
            assert!(
                heard.is_err(),
                "the reset reached the client through the partition"
            );
            net::heal_all();
            let BufResult(r, _) = timeout(Duration::from_secs(5), conn.read(Vec::with_capacity(8)))
                .await
                .unwrap();
            assert_eq!(r.unwrap_err().kind(), io::ErrorKind::ConnectionReset);
        })
        .unwrap();
}

/// Both ends gone: the server aborted while a one-way partition held its
/// RST, and the client wrote, then closed first, holding its port. The
/// RST the client's data draws from the gone server goes to the client's
/// machine, over the link, where the partition holds it: the client's
/// port stays held until the partition heals.
#[test]
fn a_reset_to_a_gone_sender_crosses_the_link() {
    sim(0)
        .block_on(async {
            let dc = machine::add_datacenter();
            let s = machine::add("server", dc);
            let c = machine::add("client", dc);
            let server_ip = s.ip();
            process::spawn_on(s, "server", || async {
                let listener = TcpListener::bind("0.0.0.0:80").await.unwrap();
                let (conn, _) = listener.accept().await.unwrap();
                sleep(Duration::from_millis(20)).await;
                socket2::SockRef::from(&conn)
                    .set_linger(Some(Duration::ZERO))
                    .unwrap();
                drop(conn);
                std::future::pending::<()>().await;
            });
            sleep(Duration::from_millis(1)).await;
            let held = Rc::new(Cell::new(None));
            let freed = Rc::new(Cell::new(None));
            let (h, f) = (held.clone(), freed.clone());
            process::spawn_on(c, "client", move || {
                let (h, f) = (h.clone(), f.clone());
                async move {
                    let port = SocketAddr::from(([0, 0, 0, 0], 40000));
                    let sock = compio::net::TcpSocket::new_v4().await.unwrap();
                    sock.bind(port).await.unwrap();
                    let mut conn = sock.connect(SocketAddr::new(server_ip, 80)).await.unwrap();
                    sleep(Duration::from_millis(50)).await;
                    // The server is gone by now; its RST is held.
                    conn.write_all(b"more").await.unwrap();
                    drop(conn);
                    sleep(Duration::from_millis(200)).await;
                    let try_bind = || {
                        let s = socket2::Socket::new(
                            socket2::Domain::IPV4,
                            socket2::Type::STREAM,
                            None,
                        )
                        .unwrap();
                        s.bind(&port.into())
                    };
                    h.set(Some(try_bind().is_err()));
                    sleep(Duration::from_secs(2)).await;
                    f.set(Some(try_bind().is_ok()));
                }
            });
            sleep(Duration::from_millis(10)).await;
            net::partition_oneway(s, c);
            sleep(Duration::from_millis(500)).await;
            assert_eq!(
                held.get(),
                Some(true),
                "the client's port is freed during the partition"
            );
            net::heal_all();
            sleep(Duration::from_secs(3)).await;
            assert_eq!(
                freed.get(),
                Some(true),
                "the client's port is freed once the RST arrives"
            );
        })
        .unwrap();
}

/// A second RST for a connection already reset changes nothing: the
/// program that read ECONNRESET reads the end after it, and a new socket
/// that took the port the reset gave back keeps it.
#[test]
fn a_second_reset_is_harmless() {
    sim(0)
        .block_on(async {
            let dc = machine::add_datacenter();
            let m = machine::add("server", dc);
            process::spawn_on(m, "server", || async {
                let listener = TcpListener::bind("0.0.0.0:80").await.unwrap();
                let _held = listener.accept().await.unwrap();
                std::future::pending::<()>().await;
            });
            sleep(Duration::from_millis(1)).await;
            let mut conn = TcpStream::connect("server:80").await.unwrap();
            let port = conn.local_addr().unwrap().port();
            sleep(Duration::from_millis(10)).await;
            // Data on its way for 500 ms when the connection is reset.
            net::add_latency(m, Group::outside(), Duration::from_millis(500));
            conn.write_all(b"late").await.unwrap();
            net::reset(m, Group::outside());
            let BufResult(r, _) = conn.read(Vec::with_capacity(8)).await;
            assert_eq!(r.unwrap_err().kind(), io::ErrorKind::ConnectionReset);
            // The picked port is free again: a new socket takes it.
            let taken = std::net::TcpListener::bind(("0.0.0.0", port)).unwrap();
            // The data reaches the reset server, which answers with an RST:
            // a second one for the client, a second of its own.
            sleep(Duration::from_secs(2)).await;
            let BufResult(r, _) = conn.read(Vec::with_capacity(8)).await;
            assert_eq!(r.unwrap(), 0, "the end after the reset, not a second error");
            let again = std::net::TcpListener::bind(("0.0.0.0", port));
            assert!(again.is_err(), "the new socket still holds the port");
            assert_eq!(taken.local_addr().unwrap().port(), port);
        })
        .unwrap();
}
