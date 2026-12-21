//! Holding and releasing links, and the view of in-flight messages, with
//! `--cfg compio_sim`.
#![cfg(all(compio_sim, target_os = "linux"))]

use std::cell::RefCell;
use std::net::SocketAddr;
use std::rc::Rc;
use std::time::Duration;

use compio::BufResult;
use compio::io::{AsyncReadExt, AsyncWrite, AsyncWriteExt};
use compio::net::{TcpListener, TcpStream, UdpSocket};
use compio::time::{sleep, timeout};
use compio_sim::machine::{self, Machine};
use compio_sim::net::{self, Group, InFlight, Protocol};
use compio_sim::{process, time};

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

fn held(messages: &[InFlight]) -> Vec<&InFlight> {
    messages.iter().filter(|m| m.held).collect()
}

async fn recv(socket: &UdpSocket, wait: Duration) -> Option<Vec<u8>> {
    let BufResult(res, buf) = timeout(wait, socket.recv_from(Vec::with_capacity(64)))
        .await
        .ok()?;
    res.unwrap();
    Some(buf)
}

/// A request over a held TCP connection waits, shows as held, and gets its
/// reply once the link is released.
#[compio_sim::test]
async fn a_held_tcp_request_is_answered_after_release() {
    let m = echo_machine().await;
    let mut conn = TcpStream::connect("echo:80").await.unwrap();
    let local = conn.local_addr().unwrap();
    net::hold(Group::outside(), m);
    let sent = time::elapsed();
    conn.write_all(b"hello ").await.unwrap();
    conn.write_all(b"world").await.unwrap();
    conn.shutdown().await.unwrap();

    sleep(Duration::from_secs(10)).await;
    let flying = net::in_flight(Group::outside(), m);
    let held = held(&flying);
    assert_eq!(held.len(), flying.len(), "{flying:?}");
    // Two data segments and the FIN, in the order they were sent.
    let lens: Vec<usize> = held.iter().map(|f| f.len).collect();
    assert_eq!(lens, [6, 5, 0]);
    for f in &held {
        assert_eq!(f.protocol, Protocol::Tcp);
        assert_eq!((f.from, f.to), (None, Some(m)));
        assert_eq!(f.source, Some(local));
        assert_eq!(f.destination, Some(SocketAddr::new(m.ip(), 80)));
        assert!(f.sent >= sent);
    }
    assert!(held.windows(2).all(|w| w[0].id < w[1].id));
    // A held segment can't be dropped.
    assert!(!net::drop_held(held[0].id));

    let released = time::elapsed();
    net::release(m, Group::outside());
    let (_, reply) = conn.read_to_end(Vec::new()).await.unwrap();
    assert_eq!(reply, b"hello world");
    assert!(time::elapsed() > released);
    assert!(net::in_flight(Group::outside(), m).is_empty());
}

/// A connect waits for the release too, and releasing a link that is not
/// held changes nothing.
#[compio_sim::test]
async fn a_held_connect_completes_after_release() {
    let m = echo_machine().await;
    net::release(Group::outside(), m);
    net::hold(m, Group::outside());
    let connect = timeout(Duration::from_secs(5), TcpStream::connect("echo:80")).await;
    assert!(connect.is_err(), "connected across a hold");
    net::hold(Group::outside(), m);
    let pending = compio::runtime::spawn(async {
        let mut conn = TcpStream::connect("echo:80").await.unwrap();
        conn.write_all(b"late").await.unwrap();
        conn.shutdown().await.unwrap();
        conn.read_to_end(Vec::new()).await.unwrap().1
    });
    sleep(Duration::from_secs(1)).await;
    let syns = net::in_flight(Group::outside(), m);
    assert!(syns.iter().all(|f| f.held && f.len == 0), "{syns:?}");
    net::release(Group::outside(), m);
    assert_eq!(pending.await.unwrap(), b"late");
}

/// A held datagram is listed and arrives on release; a dropped one never
/// does.
#[compio_sim::test]
async fn held_datagrams_arrive_on_release_unless_dropped() {
    let m = echo_machine().await;
    let socket = UdpSocket::bind("0.0.0.0:0").await.unwrap();
    let to = SocketAddr::new(m.ip(), 53);
    net::hold(Group::outside(), m);
    for msg in [&b"one"[..], b"two", b"three"] {
        socket.send_to(msg.to_vec(), to).await.unwrap();
    }
    let flying = net::in_flight(Group::outside(), m);
    assert_eq!(flying.len(), 3);
    assert!(
        flying
            .iter()
            .all(|f| f.held && f.protocol == Protocol::Udp && f.destination == Some(to))
    );
    assert!(recv(&socket, Duration::from_secs(5)).await.is_none());

    assert!(net::drop_held(flying[1].id));
    assert!(!net::drop_held(flying[1].id), "dropped twice");
    net::release(Group::outside(), m);
    let mut got = Vec::new();
    while let Some(buf) = recv(&socket, Duration::from_secs(1)).await {
        got.push(buf);
    }
    assert_eq!(got, [b"one".to_vec(), b"three".to_vec()]);
}

/// Without a hold, `in_flight` lists what is on its way, not held.
#[compio_sim::test]
async fn in_flight_lists_messages_on_their_way() {
    let m = echo_machine().await;
    let socket = UdpSocket::bind("0.0.0.0:0").await.unwrap();
    socket
        .send_to(b"ping".to_vec(), SocketAddr::new(m.ip(), 53))
        .await
        .unwrap();
    let flying = net::in_flight(m, Group::outside());
    assert_eq!(flying.len(), 1);
    assert!(!flying[0].held);
    assert_eq!(flying[0].len, 4);
    assert!(net::in_flight(m, m).is_empty());
    assert!(
        !net::drop_held(flying[0].id),
        "dropped a message on its way"
    );
    assert_eq!(
        recv(&socket, Duration::from_secs(1)).await.unwrap(),
        b"ping"
    );
}

/// A one-way hold keeps requests and lets replies through, or the other
/// way round.
#[compio_sim::test]
async fn a_oneway_hold_holds_one_direction() {
    let m = echo_machine().await;
    let socket = UdpSocket::bind("0.0.0.0:0").await.unwrap();
    let to = SocketAddr::new(m.ip(), 53);
    net::hold_oneway(m, Group::outside());
    socket.send_to(b"ping".to_vec(), to).await.unwrap();
    assert!(recv(&socket, Duration::from_secs(1)).await.is_none());
    // The request went through; the reply waits.
    let flying = net::in_flight(m, Group::outside());
    assert_eq!(flying.len(), 1);
    assert_eq!((flying[0].from, flying[0].to), (Some(m), None));
    net::release(Group::outside(), m);
    assert_eq!(
        recv(&socket, Duration::from_secs(1)).await.unwrap(),
        b"ping"
    );
}

/// A partition still in place at release drops the held datagrams and
/// keeps the TCP segments until it heals, in order.
#[compio_sim::test]
async fn a_partition_at_release_drops_datagrams_and_keeps_segments() {
    let m = echo_machine().await;
    let socket = UdpSocket::bind("0.0.0.0:0").await.unwrap();
    let mut conn = TcpStream::connect("echo:80").await.unwrap();
    net::hold(Group::outside(), m);
    socket
        .send_to(b"lost".to_vec(), SocketAddr::new(m.ip(), 53))
        .await
        .unwrap();
    conn.write_all(b"first ").await.unwrap();
    net::partition(Group::outside(), m);
    // Sent while both hold: the partition keeps it.
    conn.write_all(b"second").await.unwrap();
    conn.shutdown().await.unwrap();
    net::release(Group::outside(), m);
    let flying = net::in_flight(Group::outside(), m);
    let lens: Vec<usize> = flying.iter().map(|f| f.len).collect();
    assert_eq!(lens, [6, 6, 0], "{flying:?}");
    assert!(flying.iter().all(|f| f.held && f.protocol == Protocol::Tcp));
    net::heal(Group::outside(), m);
    let (_, reply) = conn.read_to_end(Vec::new()).await.unwrap();
    assert_eq!(reply, b"first second");
    assert!(recv(&socket, Duration::from_secs(1)).await.is_none());
}

/// `heal_all` releases every hold.
#[compio_sim::test]
async fn heal_all_releases_holds() {
    let m = echo_machine().await;
    let mut conn = TcpStream::connect("echo:80").await.unwrap();
    net::hold(Group::outside(), m);
    conn.write_all(b"held").await.unwrap();
    net::partition(Group::outside(), m);
    conn.write_all(b" and cut").await.unwrap();
    conn.shutdown().await.unwrap();
    net::heal_all();
    let (_, reply) = conn.read_to_end(Vec::new()).await.unwrap();
    assert_eq!(reply, b"held and cut");
}

/// A client on `machine` that connects to `to`, waits a second, sends
/// `bye` and a datagram, and stays.
fn client(machine: Machine, to: SocketAddr) -> process::Process {
    process::spawn_on(machine, "client", move || async move {
        let mut conn = TcpStream::connect(to).await.unwrap();
        sleep(Duration::from_secs(1)).await;
        conn.write_all(b"bye").await.unwrap();
        let udp = UdpSocket::bind("0.0.0.0:0").await.unwrap();
        udp.send_to(b"x".to_vec(), SocketAddr::new(to.ip(), 53))
            .await
            .unwrap();
        std::future::pending::<()>().await;
    })
}

/// A machine that loses power loses what the holds kept from it; a process
/// that is killed has its data and FIN delivered on release.
#[compio_sim::test]
async fn power_loss_drops_what_is_held_from_the_machine() {
    let dc = machine::add_datacenter();
    let (a, b, c) = (
        machine::add("a", dc),
        machine::add("b", dc),
        machine::add("c", dc),
    );
    let got = Rc::new(RefCell::new(Vec::new()));
    let sink = got.clone();
    process::spawn_on(b, "sink", move || {
        let got = sink.clone();
        async move {
            let listener = TcpListener::bind("0.0.0.0:80").await.unwrap();
            loop {
                let (mut conn, _) = listener.accept().await.unwrap();
                let got = got.clone();
                compio::runtime::spawn(async move {
                    let BufResult(_, buf) = conn.read_to_end(Vec::new()).await;
                    got.borrow_mut().push(buf);
                })
                .detach();
            }
        }
    });
    sleep(Duration::from_millis(1)).await;
    let to = SocketAddr::new(b.ip(), 80);

    // Power loss: the held segment and datagram are gone.
    client(a, to);
    sleep(Duration::from_millis(100)).await;
    net::hold(a, b);
    sleep(Duration::from_secs(1)).await;
    let flying = net::in_flight(a, b);
    let mut protocols: Vec<_> = flying.iter().map(|f| (f.held, f.protocol)).collect();
    protocols.dedup();
    assert_eq!(
        protocols,
        [(true, Protocol::Tcp), (true, Protocol::Udp)],
        "{flying:?}"
    );
    machine::kill(a);
    assert!(net::in_flight(a, b).is_empty());
    net::release(a, b);
    sleep(Duration::from_secs(1)).await;
    assert!(got.borrow().is_empty());

    // A killed process: its kernel still sends the data, then the FIN.
    let p = client(c, to);
    sleep(Duration::from_millis(100)).await;
    net::hold(c, b);
    sleep(Duration::from_secs(1)).await;
    process::kill(p);
    sleep(Duration::from_millis(100)).await;
    assert!(got.borrow().is_empty(), "delivered across the hold");
    net::release(c, b);
    sleep(Duration::from_secs(1)).await;
    assert_eq!(*got.borrow(), [b"bye".to_vec()]);
}
