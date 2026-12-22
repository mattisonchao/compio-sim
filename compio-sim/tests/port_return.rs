//! How the ports and addresses a connect picks meet the network's faults
//! and settings, with `--cfg compio_sim`: a broken or reset connection gives
//! its picked port back within the machine's ephemeral range, and the
//! unspecified address means loopback while group and broadcast addresses
//! keep their meaning.
#![cfg(all(compio_sim, target_os = "linux"))]

use std::io::ErrorKind;
use std::net::{Ipv4Addr, SocketAddr};
use std::time::Duration;

use compio::BufResult;
use compio::io::{AsyncRead, AsyncWriteExt};
use compio::net::{TcpListener, TcpStream, UdpSocket};
use compio::time::sleep;
use compio_sim::machine::{self, Machine};
use compio_sim::net::{self, Group, TcpFailure};
use compio_sim::process;
use socket2::SockRef;

/// The only port the code outside any process may pick.
const PORT: u16 = 42000;

/// A machine named `server` that accepts TCP connections on port 80 and
/// keeps them open.
async fn server() -> Machine {
    let m = machine::add("server", machine::add_datacenter());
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

/// A connect to the server picks the one port of the range, and a second
/// one to it fails until the first gives the port back.
async fn connect_on_the_only_port() -> TcpStream {
    let conn = TcpStream::connect("server:80").await.unwrap();
    assert_eq!(conn.local_addr().unwrap().port(), PORT);
    let err = TcpStream::connect("server:80").await.unwrap_err();
    assert_eq!(err.kind(), ErrorKind::AddrNotAvailable);
    conn
}

/// A random TCP failure gives the picked port back, as a reset does: the
/// next connect takes it again, from the machine's ephemeral range.
#[compio_sim::test]
async fn a_tcp_failure_gives_back_the_picked_port() {
    let m = server().await;
    net::set_ephemeral_ports(Group::outside(), PORT..=PORT);
    let mut conn = connect_on_the_only_port().await;
    net::set_tcp_failure_between(Group::outside(), m, TcpFailure::new().rate(1.0));
    conn.write_all(b"breaks").await.unwrap();
    let BufResult(res, _) = conn.read(Vec::with_capacity(8)).await;
    assert_eq!(res.unwrap_err().kind(), ErrorKind::ConnectionReset);
    net::set_tcp_failure_between(Group::outside(), m, TcpFailure::new());
    let again = TcpStream::connect("server:80").await.unwrap();
    assert_eq!(again.local_addr().unwrap().port(), PORT);
}

/// `net::reset` gives the picked port back too.
#[compio_sim::test]
async fn a_reset_gives_back_the_picked_port() {
    let m = server().await;
    net::set_ephemeral_ports(Group::outside(), PORT..=PORT);
    let _conn = connect_on_the_only_port().await;
    net::reset(Group::outside(), m);
    let again = TcpStream::connect("server:80").await.unwrap();
    assert_eq!(again.local_addr().unwrap().port(), PORT);
}

/// A connect that a failure refuses gives its picked port back.
#[compio_sim::test]
async fn a_refused_connect_gives_back_the_picked_port() {
    let m = server().await;
    net::set_ephemeral_ports(Group::outside(), PORT..=PORT);
    net::set_tcp_failure_between(Group::outside(), m, TcpFailure::new().rate(1.0));
    let err = TcpStream::connect("server:80").await.unwrap_err();
    assert_eq!(err.kind(), ErrorKind::ConnectionRefused);
    net::set_tcp_failure_between(Group::outside(), m, TcpFailure::new());
    let again = TcpStream::connect("server:80").await.unwrap();
    assert_eq!(again.local_addr().unwrap().port(), PORT);
}

/// A datagram connect to `0.0.0.0` names loopback, while one to a group or
/// the broadcast address keeps it as the peer, and sends reach it.
#[compio_sim::test]
async fn unspecified_is_loopback_but_groups_and_broadcast_stay() {
    let group = Ipv4Addr::new(239, 7, 7, 7);
    let member = UdpSocket::bind("0.0.0.0:5000").await.unwrap();
    SockRef::from(&member)
        .join_multicast_v4(&group, &Ipv4Addr::UNSPECIFIED)
        .unwrap();

    let local = UdpSocket::bind("0.0.0.0:0").await.unwrap();
    local.connect((Ipv4Addr::UNSPECIFIED, 5000)).await.unwrap();
    assert_eq!(
        local.peer_addr().unwrap(),
        SocketAddr::from((Ipv4Addr::LOCALHOST, 5000))
    );

    let to_group = UdpSocket::bind("0.0.0.0:0").await.unwrap();
    to_group.connect((group, 5000)).await.unwrap();
    assert_eq!(
        to_group.peer_addr().unwrap(),
        SocketAddr::from((group, 5000))
    );
    to_group.send(b"group".to_vec()).await.0.unwrap();
    let BufResult(res, buf) = member.recv_from(Vec::with_capacity(8)).await;
    res.unwrap();
    assert_eq!(buf, b"group");

    let to_all = UdpSocket::bind("0.0.0.0:0").await.unwrap();
    SockRef::from(&to_all).set_broadcast(true).unwrap();
    to_all.connect((Ipv4Addr::BROADCAST, 5000)).await.unwrap();
    assert_eq!(
        to_all.peer_addr().unwrap(),
        SocketAddr::from((Ipv4Addr::BROADCAST, 5000))
    );
    to_all.send(b"all".to_vec()).await.0.unwrap();
    let BufResult(res, buf) = member.recv_from(Vec::with_capacity(8)).await;
    res.unwrap();
    assert_eq!(buf, b"all");
}

/// A TCP connect to `0.0.0.0` reaches a listener of the same machine over
/// loopback, as on Linux.
#[compio_sim::test]
async fn a_tcp_connect_to_unspecified_reaches_loopback() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let conn = TcpStream::connect((Ipv4Addr::UNSPECIFIED, port))
        .await
        .unwrap();
    assert_eq!(
        conn.peer_addr().unwrap(),
        SocketAddr::from((Ipv4Addr::LOCALHOST, port))
    );
}
