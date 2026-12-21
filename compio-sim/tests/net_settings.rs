//! Configured ephemeral ports and socket buffers, and the count of
//! established connections, with `--cfg compio_sim`.
#![cfg(all(compio_sim, target_os = "linux"))]

use std::io::ErrorKind;
use std::time::Duration;

use compio::io::{AsyncWrite, AsyncWriteExt};
use compio::net::{TcpListener, TcpStream, UdpSocket};
use compio::time::{sleep, timeout};
use compio_sim::machine::{self, Machine};
use compio_sim::net::{self, Group};
use compio_sim::{Builder, process};

/// A machine named `server` that accepts TCP connections on port 80 and
/// keeps them open without reading.
async fn server_machine() -> Machine {
    let dc = machine::add_datacenter();
    let m = machine::add("server", dc);
    process::spawn_on(m, "server", || async {
        let listener = TcpListener::bind("0.0.0.0:80").await.unwrap();
        let mut open = Vec::new();
        loop {
            let (conn, _) = listener.accept().await.unwrap();
            open.push(conn);
        }
    });
    sleep(Duration::from_millis(1)).await;
    m
}

fn buffers(socket: socket2::SockRef<'_>) -> (usize, usize) {
    (
        socket.send_buffer_size().unwrap(),
        socket.recv_buffer_size().unwrap(),
    )
}

/// The builder's range bounds the ports binds to port 0 pick, until it
/// runs out.
#[test]
fn the_builder_sets_the_ephemeral_ports() {
    compio_sim::on_fresh_thread(|| {
        let mut sim = Builder::new()
            .ephemeral_ports(50000..=50009)
            .build()
            .unwrap();
        sim.block_on(async {
            let mut sockets = Vec::new();
            for _ in 0..10 {
                let socket = UdpSocket::bind("0.0.0.0:0").await.unwrap();
                let port = socket.local_addr().unwrap().port();
                assert!((50000..=50009).contains(&port), "{port}");
                sockets.push(socket);
            }
            let err = UdpSocket::bind("0.0.0.0:0").await.unwrap_err();
            assert_eq!(err.kind(), ErrorKind::AddrInUse);
            // A port given back is free again.
            sockets.pop();
            UdpSocket::bind("0.0.0.0:0").await.unwrap();
        })
        .unwrap();
    });
}

/// A machine's own range applies to its sockets only.
#[compio_sim::test]
async fn a_machine_has_its_own_range() {
    let dc = machine::add_datacenter();
    let m = machine::add("narrow", dc);
    net::set_ephemeral_ports(m, 41000..=41000);
    let port = std::rc::Rc::new(std::cell::Cell::new(0));
    let seen = port.clone();
    process::spawn_on(m, "binder", move || {
        let seen = seen.clone();
        async move {
            let a = UdpSocket::bind("0.0.0.0:0").await.unwrap();
            let err = UdpSocket::bind("0.0.0.0:0").await.unwrap_err();
            assert_eq!(err.kind(), ErrorKind::AddrInUse);
            seen.set(a.local_addr().unwrap().port());
            std::future::pending::<()>().await;
        }
    });
    sleep(Duration::from_millis(10)).await;
    assert_eq!(port.get(), 41000);
    let outside = UdpSocket::bind("0.0.0.0:0").await.unwrap();
    assert!((32768..=60999).contains(&outside.local_addr().unwrap().port()));
}

/// Connects to one peer run out of ports with `EADDRNOTAVAIL`.
#[compio_sim::test]
async fn connects_run_out_of_ports() {
    server_machine().await;
    net::set_ephemeral_ports(Group::outside(), 42000..=42001);
    let a = TcpStream::connect("server:80").await.unwrap();
    let b = TcpStream::connect("server:80").await.unwrap();
    let mut ports = [
        a.local_addr().unwrap().port(),
        b.local_addr().unwrap().port(),
    ];
    ports.sort_unstable();
    assert_eq!(ports, [42000, 42001]);
    let err = TcpStream::connect("server:80").await.unwrap_err();
    assert_eq!(err.kind(), ErrorKind::AddrNotAvailable);
}

/// New sockets report the configured buffer sizes until they set their
/// own; Unix sockets keep Linux's.
#[test]
fn the_builder_sets_the_default_buffers() {
    compio_sim::on_fresh_thread(|| {
        let mut sim = Builder::new()
            .tcp_buffers(4096, 8192)
            .udp_buffers(1000, 2000)
            .build()
            .unwrap();
        sim.block_on(async {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let client = TcpStream::connect(listener.local_addr().unwrap())
                .await
                .unwrap();
            let (server, _) = listener.accept().await.unwrap();
            assert_eq!(buffers(socket2::SockRef::from(&client)), (4096, 8192));
            assert_eq!(buffers(socket2::SockRef::from(&server)), (4096, 8192));
            let udp = UdpSocket::bind("127.0.0.1:0").await.unwrap();
            assert_eq!(buffers(socket2::SockRef::from(&udp)), (1000, 2000));
            socket2::SockRef::from(&udp)
                .set_send_buffer_size(3000)
                .unwrap();
            assert_eq!(buffers(socket2::SockRef::from(&udp)), (6000, 2000));
        })
        .unwrap();
    });
}

/// Without settings, sockets report Linux's defaults: TCP's own, and
/// `net.core`'s for UDP.
#[compio_sim::test]
async fn the_default_buffers_are_linux_defaults() {
    let udp = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    assert_eq!(buffers(socket2::SockRef::from(&udp)), (212_992, 212_992));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let client = TcpStream::connect(listener.local_addr().unwrap())
        .await
        .unwrap();
    assert_eq!(buffers(socket2::SockRef::from(&client)), (16384, 131_072));
}

/// Small TCP buffers make a writer wait for a peer that does not read.
#[test]
fn small_tcp_buffers_hold_a_writer_back() {
    let finishes = |small: bool| {
        compio_sim::on_fresh_thread(move || {
            let mut builder = Builder::new();
            if small {
                builder.tcp_buffers(1024, 1024);
            }
            let mut sim = builder.build().unwrap();
            sim.block_on(async {
                server_machine().await;
                let mut conn = TcpStream::connect("server:80").await.unwrap();
                let data = vec![7u8; 64 << 10];
                timeout(Duration::from_secs(1), conn.write_all(data))
                    .await
                    .is_ok()
            })
            .unwrap()
        })
    };
    assert!(finishes(false));
    assert!(!finishes(true));
}

/// The count of established connections follows connects, closes and
/// resets, per machine and overall.
#[compio_sim::test]
async fn established_connections_are_counted() {
    let m = server_machine().await;
    assert_eq!(net::established(Group::all()), 0);
    let mut a = TcpStream::connect("server:80").await.unwrap();
    let _b = TcpStream::connect("server:80").await.unwrap();
    sleep(Duration::from_millis(10)).await;
    assert_eq!(net::established(Group::outside()), 2);
    assert_eq!(net::established(m), 2);
    assert_eq!(net::established(Group::all()), 4);
    // A half-closed connection is no longer established at either end.
    a.shutdown().await.unwrap();
    sleep(Duration::from_millis(10)).await;
    assert_eq!(net::established(Group::all()), 2);
    net::reset(Group::outside(), m);
    assert_eq!(net::established(Group::all()), 0);
}

/// Settings equal to the defaults draw and do what the defaults do.
#[test]
fn default_settings_change_nothing() {
    let digest = |explicit: bool| {
        compio_sim::on_fresh_thread(move || {
            let mut builder = Builder::new();
            builder.seed(9);
            if explicit {
                builder
                    .ephemeral_ports(32768..=60999)
                    .tcp_buffers(16384, 131_072)
                    .udp_buffers(212_992, 212_992);
            }
            let mut sim = builder.build().unwrap();
            sim.block_on(async {
                server_machine().await;
                for _ in 0..5 {
                    let mut conn = TcpStream::connect("server:80").await.unwrap();
                    conn.write_all(vec![1u8; 4096]).await.0.unwrap();
                }
            })
            .unwrap();
            sim.trace().digest()
        })
    };
    assert_eq!(digest(false), digest(true));
}
