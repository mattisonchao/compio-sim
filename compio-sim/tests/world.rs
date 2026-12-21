//! The simulated network and disks, with `--cfg compio_sim`.
#![cfg(all(compio_sim, target_os = "linux"))]

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::time::Duration;

use compio::BufResult;
use compio::fs::{File, OpenOptions};
use compio::io::{AsyncRead, AsyncReadAtExt, AsyncReadExt, AsyncWriteAtExt, AsyncWriteExt};
use compio::net::{TcpListener, TcpStream, UdpSocket, UnixListener, UnixStream};
use compio_sim::{Builder, Sim};

fn sim(seed: u64) -> Sim {
    Builder::new().seed(seed).build().unwrap()
}

/// A client and a server exchange a request and a response over TCP.
async fn echo() -> Duration {
    let listener = TcpListener::bind("10.0.0.2:80").await.unwrap();
    let server = compio::runtime::spawn(async move {
        let (mut stream, peer) = listener.accept().await.unwrap();
        assert_eq!(peer.ip(), IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1)));
        let (_, buf) = stream.read_exact(Vec::with_capacity(5)).await.unwrap();
        stream.write_all(buf).await.unwrap();
    });
    let mut client = TcpStream::connect("10.0.0.2:80").await.unwrap();
    client.write_all(b"hello".to_vec()).await.unwrap();
    let (_, buf) = client.read_exact(Vec::with_capacity(5)).await.unwrap();
    assert_eq!(buf, b"hello");
    server.await.unwrap();
    compio_sim::time::elapsed()
}

#[test]
fn tcp_echo_takes_network_time() {
    let elapsed = sim(1).block_on(echo()).unwrap();
    // Handshake, request and response: at least four one-way trips.
    assert!(elapsed >= Duration::from_micros(200), "{elapsed:?}");
}

#[test]
fn same_seed_same_run() {
    let run = |seed| {
        let mut sim = sim(seed);
        let elapsed = sim.block_on(echo()).unwrap();
        (elapsed, sim.trace())
    };
    let (a, trace_a) = run(7);
    let (b, trace_b) = run(7);
    assert_eq!(a, b);
    assert_eq!(trace_a, trace_b);
    let (c, _) = run(8);
    assert_ne!(a, c, "another seed draws other latencies");
}

#[test]
fn tcp_close_gives_eof_and_refused_without_listener() {
    sim(2)
        .block_on(async {
            let err = TcpStream::connect("10.0.0.9:1").await.unwrap_err();
            assert_eq!(err.kind(), std::io::ErrorKind::ConnectionRefused);

            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let mut client = TcpStream::connect(addr).await.unwrap();
            let (server, _) = listener.accept().await.unwrap();
            drop(server);
            let BufResult(n, _) = client.read(Vec::with_capacity(8)).await;
            assert_eq!(n.unwrap(), 0);
        })
        .unwrap();
}

#[test]
fn udp_datagrams() {
    sim(3)
        .block_on(async {
            let a = UdpSocket::bind("127.0.0.1:0").await.unwrap();
            let b = UdpSocket::bind("127.0.0.1:0").await.unwrap();
            a.send_to(b"0123456789".to_vec(), b.local_addr().unwrap())
                .await
                .unwrap();
            let BufResult(res, buf) = b.recv_from(Vec::with_capacity(4)).await;
            let (n, from) = res.unwrap();
            assert_eq!((n, &buf[..]), (4, &b"0123"[..]));
            assert_eq!(from, a.local_addr().unwrap());
        })
        .unwrap();
}

#[test]
fn unix_stream() {
    sim(4)
        .block_on(async {
            compio_sim::fs::create_dir_all("/run").unwrap();
            let listener = UnixListener::bind("/run/app.sock").await.unwrap();
            let mut client = UnixStream::connect("/run/app.sock").await.unwrap();
            let (mut server, _) = listener.accept().await.unwrap();
            client.write_all(b"ping".to_vec()).await.unwrap();
            let (_, buf) = server.read_exact(Vec::with_capacity(4)).await.unwrap();
            assert_eq!(buf, b"ping");
            // The socket file stays after the listener closes.
            drop(listener);
            assert!(compio::fs::metadata("/run/app.sock").await.is_ok());
        })
        .unwrap();
}

#[test]
fn names_resolve_through_the_registry() {
    sim(5)
        .block_on(async {
            compio_sim::net::add_host("db.cluster", IpAddr::V4(Ipv4Addr::new(10, 0, 0, 7)));
            let listener = TcpListener::bind("10.0.0.7:5432").await.unwrap();
            let client = TcpStream::connect("db.cluster:5432").await.unwrap();
            let (_, peer) = listener.accept().await.unwrap();
            assert_eq!(
                client.peer_addr().unwrap(),
                SocketAddr::from(([10, 0, 0, 7], 5432))
            );
            assert_eq!(peer, client.local_addr().unwrap());
            assert!(TcpStream::connect("nowhere.cluster:1").await.is_err());
        })
        .unwrap();
}

#[test]
fn only_synced_data_survives_power_loss() {
    sim(6)
        .block_on(async {
            compio_sim::fs::create_dir_all("/data").unwrap();
            let mut file = OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .open("/data/log")
                .await
                .unwrap();
            // The new name is durable once its directory is synced.
            File::open("/data").await.unwrap().sync_all().await.unwrap();
            file.write_all_at(b"durable".to_vec(), 0).await.unwrap();
            file.sync_data().await.unwrap();
            file.write_all_at(b" and lost".to_vec(), 7).await.unwrap();
            let (_, buf) = file.read_to_end_at(Vec::new(), 0).await.unwrap();
            assert_eq!(buf, b"durable and lost");

            // The snapshot is what a power loss keeps with every unsynced write
            // lost.
            let image = compio_sim::fs::Disk::current().snapshot();
            assert_eq!(image.read("/data/log"), Some(&b"durable"[..]));
        })
        .unwrap();
}

#[test]
fn blocking_tasks_run_on_the_sim_thread() {
    sim(9)
        .block_on(async {
            let thread = std::thread::current().id();
            let id = compio::runtime::spawn_blocking(move || std::thread::current().id())
                .await
                .unwrap();
            assert_eq!(id, thread);
        })
        .unwrap();
}

#[test]
fn a_pending_accept_with_nothing_else_is_a_deadlock() {
    let err = sim(10)
        .block_on(async {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let _ = listener.accept().await;
        })
        .unwrap_err();
    assert!(matches!(err, compio_sim::Error::Deadlock { .. }), "{err}");
}

#[test]
fn an_op_submitted_by_the_last_task_to_run_completes() {
    sim(11)
        .block_on(async {
            let task = compio::runtime::spawn(async {
                let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
                let recv = socket.recv_from(Vec::with_capacity(8));
                let _ = compio::time::timeout(Duration::from_millis(1), recv).await;
                // The close waits for the cancelled receive to let go of the
                // socket, then is the only op left when its task yields.
                socket.close().await.unwrap();
            });
            task.await.unwrap();
        })
        .unwrap();
}

#[test]
fn udp_loss_drops_datagrams() {
    let mut builder = Builder::new();
    builder.seed(12).udp_loss(1.0);
    builder
        .build()
        .unwrap()
        .block_on(async {
            let a = UdpSocket::bind("127.0.0.1:0").await.unwrap();
            let b = UdpSocket::bind("127.0.0.1:0").await.unwrap();
            a.send_to(b"lost".to_vec(), b.local_addr().unwrap())
                .await
                .unwrap();
            let recv = b.recv_from(Vec::with_capacity(8));
            let res = compio::time::timeout(Duration::from_secs(1), recv).await;
            assert!(res.is_err(), "a datagram arrived");
        })
        .unwrap();
}

#[test]
fn reads_return_chunks_drawn_from_the_seed() {
    let sizes = |seed| {
        Builder::new()
            .seed(seed)
            .max_read_chunk(7)
            .build()
            .unwrap()
            .block_on(async {
                let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
                let addr = listener.local_addr().unwrap();
                let mut client = TcpStream::connect(addr).await.unwrap();
                let (mut server, _) = listener.accept().await.unwrap();
                client.write_all(vec![1u8; 1000]).await.unwrap();
                let (mut sizes, mut total) = (Vec::new(), 0);
                while total < 1000 {
                    let BufResult(n, _) = server.read(Vec::with_capacity(64)).await;
                    let n = n.unwrap();
                    sizes.push(n);
                    total += n;
                }
                sizes
            })
            .unwrap()
    };
    let a = sizes(1);
    assert!(a.iter().all(|n| (1..=7).contains(n)), "{a:?}");
    assert!(a.iter().any(|n| *n < 7), "{a:?}");
    assert_eq!(a, sizes(1));
    assert_ne!(a, sizes(2));
}

#[test]
fn a_writer_blocked_on_full_buffers_fails_when_the_peer_closes() {
    sim(3)
        .block_on(async {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let mut client = TcpStream::connect(addr).await.unwrap();
            let (server, _) = listener.accept().await.unwrap();
            let writer =
                compio::runtime::spawn(async move { client.write_all(vec![0u8; 1 << 20]).await.0 });
            compio::time::sleep(Duration::from_millis(100)).await;
            assert!(!writer.is_finished(), "nobody reads, so the write waits");
            // Closing with unread data resets the connection, and the reset
            // is what the blocked write reports.
            drop(server);
            let err = writer.await.unwrap().unwrap_err();
            assert_eq!(err.kind(), std::io::ErrorKind::ConnectionReset);
        })
        .unwrap();
}

#[test]
fn net_latency_sets_the_delay_of_every_packet() {
    let elapsed = |min, max| {
        Builder::new()
            .net_latency(min, max)
            .build()
            .unwrap()
            .block_on(echo())
            .unwrap()
    };
    // Handshake, request and response: four one-way trips.
    let ms = Duration::from_millis(1);
    assert_eq!(elapsed(ms, ms), 4 * ms);
    assert_eq!(elapsed(Duration::ZERO, Duration::ZERO), Duration::ZERO);
    let ranged = elapsed(ms, 2 * ms);
    assert!((4 * ms..=8 * ms).contains(&ranged), "{ranged:?}");
}

#[test]
#[should_panic(expected = "greater than max")]
fn net_latency_rejects_an_empty_range() {
    Builder::new().net_latency(Duration::from_millis(2), Duration::from_millis(1));
}

#[test]
fn a_name_can_be_removed_and_pointed_elsewhere() {
    use compio_sim::net::{add_host, remove_host};

    sim(5)
        .block_on(async {
            let old = IpAddr::V4(Ipv4Addr::new(10, 0, 0, 7));
            let new = IpAddr::V4(Ipv4Addr::new(10, 0, 0, 8));
            let _old = TcpListener::bind("10.0.0.7:80").await.unwrap();
            let _new = TcpListener::bind("10.0.0.8:80").await.unwrap();
            add_host("Db.Cluster", old);
            let peer = |s: TcpStream| s.peer_addr().unwrap().ip();
            assert_eq!(
                peer(TcpStream::connect("db.cluster:80").await.unwrap()),
                old
            );

            remove_host("DB.cluster");
            assert!(TcpStream::connect("db.cluster:80").await.is_err());
            add_host("db.cluster", new);
            assert_eq!(
                peer(TcpStream::connect("db.cluster:80").await.unwrap()),
                new
            );

            // localhost falls back to the loopback address.
            add_host("localhost", new);
            remove_host("localhost");
            let _local = TcpListener::bind("127.0.0.1:81").await.unwrap();
            let local = TcpStream::connect("localhost:81").await.unwrap();
            assert_eq!(peer(local), IpAddr::V4(Ipv4Addr::LOCALHOST));
        })
        .unwrap();
}
