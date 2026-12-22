//! How UDP's errors and addresses meet the network's faults and multicast,
//! with `--cfg compio_sim`: only a datagram that arrives at a closed port
//! brings back a refusal, a shutdown or a pending error stops group and
//! broadcast sends too, and a send to the unspecified address goes over
//! loopback while a group address keeps its meaning.
#![cfg(all(compio_sim, target_os = "linux"))]

use std::io::ErrorKind;
use std::net::{Ipv4Addr, Shutdown, SocketAddr};
use std::time::Duration;

use compio::BufResult;
use compio::net::UdpSocket;
use compio::time::sleep;
use compio_sim::machine::{self, Machine};
use compio_sim::net::{self, Group};
use socket2::SockRef;

const GROUP: Ipv4Addr = Ipv4Addr::new(239, 9, 9, 9);

/// A machine with nothing bound on port 9, and a socket connected there.
async fn connected_to_a_closed_port() -> (Machine, UdpSocket) {
    let m = machine::add("closed", machine::add_datacenter());
    let socket = UdpSocket::bind("0.0.0.0:0").await.unwrap();
    socket.connect((m.ip(), 9)).await.unwrap();
    (m, socket)
}

async fn send(socket: &UdpSocket) -> Result<usize, ErrorKind> {
    let BufResult(res, _) = socket.send(b"x".to_vec()).await;
    res.map_err(|e| e.kind())
}

/// A held datagram brings back no refusal until the release lets it
/// arrive; the next send then reports it.
#[compio_sim::test]
async fn a_held_datagram_refuses_only_after_release() {
    let (m, socket) = connected_to_a_closed_port().await;
    net::hold(Group::outside(), m);
    assert_eq!(send(&socket).await, Ok(1));
    sleep(Duration::from_millis(50)).await;
    assert_eq!(send(&socket).await, Ok(1), "a refusal while held");
    net::release(Group::outside(), m);
    sleep(Duration::from_millis(50)).await;
    assert_eq!(send(&socket).await, Err(ErrorKind::ConnectionRefused));
}

/// A datagram a partition or loss drops never arrives, so it brings back
/// no refusal.
#[compio_sim::test]
async fn a_dropped_datagram_refuses_nothing() {
    let (m, socket) = connected_to_a_closed_port().await;
    net::partition(Group::outside(), m);
    assert_eq!(send(&socket).await, Ok(1));
    sleep(Duration::from_millis(50)).await;
    net::heal_all();
    net::set_udp_loss(1.0);
    assert_eq!(send(&socket).await, Ok(1));
    sleep(Duration::from_millis(50)).await;
    assert_eq!(send(&socket).await, Ok(1), "a refusal for a lost datagram");
}

/// After a shutdown for writing, sends to a group or the broadcast
/// address fail with `EPIPE` too.
#[compio_sim::test]
async fn a_shutdown_stops_group_and_broadcast_sends() {
    let socket = UdpSocket::bind("0.0.0.0:0").await.unwrap();
    SockRef::from(&socket).set_broadcast(true).unwrap();
    socket.connect((GROUP, 5000)).await.unwrap();
    SockRef::from(&socket).shutdown(Shutdown::Write).unwrap();
    assert_eq!(send(&socket).await, Err(ErrorKind::BrokenPipe));
    let BufResult(res, _) = socket
        .send_to(b"x".to_vec(), (Ipv4Addr::BROADCAST, 5000))
        .await;
    assert_eq!(res.unwrap_err().kind(), ErrorKind::BrokenPipe);
}

/// A refusal pending on a socket is reported by its next send, even one
/// to a group.
#[compio_sim::test]
async fn a_pending_refusal_comes_before_a_group_send() {
    let (_m, socket) = connected_to_a_closed_port().await;
    assert_eq!(send(&socket).await, Ok(1));
    sleep(Duration::from_millis(50)).await;
    let BufResult(res, _) = socket.send_to(b"x".to_vec(), (GROUP, 5000)).await;
    assert_eq!(res.unwrap_err().kind(), ErrorKind::ConnectionRefused);
    let BufResult(res, _) = socket.send_to(b"x".to_vec(), (GROUP, 5000)).await;
    res.unwrap();
}

/// A send to `0.0.0.0` reaches a socket of the same machine over
/// loopback, while a send to a group still reaches its members.
#[compio_sim::test]
async fn a_send_to_unspecified_goes_over_loopback() {
    let receiver = UdpSocket::bind("0.0.0.0:5000").await.unwrap();
    SockRef::from(&receiver)
        .join_multicast_v4(&GROUP, &Ipv4Addr::UNSPECIFIED)
        .unwrap();
    let sender = UdpSocket::bind("0.0.0.0:0").await.unwrap();
    for to in [Ipv4Addr::UNSPECIFIED, GROUP] {
        sender.send_to(b"hi".to_vec(), (to, 5000)).await.0.unwrap();
        let BufResult(res, buf) = receiver.recv_from(Vec::with_capacity(8)).await;
        let (_, from) = res.unwrap();
        assert_eq!(buf, b"hi");
        if to.is_unspecified() {
            assert_eq!(
                from,
                SocketAddr::from((Ipv4Addr::LOCALHOST, sender.local_addr().unwrap().port()))
            );
        }
    }
}
