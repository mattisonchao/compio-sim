//! UDP multicast and broadcast on the simulated network, with
//! `--cfg compio_sim`.
#![cfg(all(compio_sim, target_os = "linux"))]

use std::cell::RefCell;
use std::io::ErrorKind;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::rc::Rc;
use std::time::Duration;

use compio::BufResult;
use compio::net::UdpSocket;
use compio::time::sleep;
use compio_sim::machine::{self, Datacenter, Machine};
use compio_sim::net::{self, Group};
use compio_sim::process;
use socket2::SockRef;

const GROUP: Ipv4Addr = Ipv4Addr::new(239, 1, 2, 3);
const PORT: u16 = 5000;

/// What each machine's listener received: its name and the payload.
type Seen = Rc<RefCell<Vec<(String, String)>>>;

/// How a listener sets up its socket.
#[derive(Clone, Copy)]
enum Listen {
    /// Bound to the wildcard, joined to `GROUP`.
    Member,
    /// Bound to the wildcard, joined to nothing.
    Plain,
}

/// A machine `name` in `dc` whose process listens on `PORT` as `how` says
/// and records what arrives.
async fn listener(name: &str, dc: Datacenter, how: Listen, seen: &Seen) -> Machine {
    let m = machine::add(name, dc);
    let (seen, me) = (seen.clone(), name.to_string());
    process::spawn_on(m, "listener", move || {
        let (seen, me) = (seen.clone(), me.clone());
        async move {
            let socket = UdpSocket::bind(("0.0.0.0", PORT)).await.unwrap();
            match how {
                Listen::Member => SockRef::from(&socket)
                    .join_multicast_v4(&GROUP, &Ipv4Addr::UNSPECIFIED)
                    .unwrap(),
                Listen::Plain => {}
            }
            loop {
                let BufResult(res, buf) = socket.recv_from(Vec::with_capacity(64)).await;
                res.unwrap();
                let text = String::from_utf8(buf).unwrap();
                seen.borrow_mut().push((me.clone(), text));
            }
        }
    });
    m
}

fn names(seen: &Seen) -> Vec<String> {
    let mut names: Vec<String> = seen.borrow().iter().map(|(n, _)| n.clone()).collect();
    names.sort();
    names
}

async fn sender() -> UdpSocket {
    UdpSocket::bind("0.0.0.0:0").await.unwrap()
}

async fn send(socket: &UdpSocket, to: impl Into<SocketAddr>, text: &str) -> std::io::Result<()> {
    socket
        .send_to(text.as_bytes().to_vec(), to.into())
        .await
        .0
        .map(|_| ())
}

/// A datagram to a group reaches the members on the subnet, each once,
/// and no one else.
#[compio_sim::test]
async fn members_receive_what_is_sent_to_their_group() {
    let seen = Seen::default();
    let dc = machine::add_datacenter();
    listener("a", dc, Listen::Member, &seen).await;
    listener("b", dc, Listen::Member, &seen).await;
    listener("c", dc, Listen::Plain, &seen).await;
    sleep(Duration::from_millis(10)).await;
    send(&sender().await, (GROUP, PORT), "hello").await.unwrap();
    sleep(Duration::from_millis(10)).await;
    assert_eq!(names(&seen), ["a", "b"]);
    assert!(seen.borrow().iter().all(|(_, t)| t == "hello"));
}

/// With `IP_MULTICAST_ALL`, the default, a socket takes a group that
/// another socket of its machine joined; without it, only its own groups.
#[compio_sim::test]
async fn multicast_all_follows_the_machine_membership() {
    let seen = Seen::default();
    let dc = machine::add_datacenter();
    // The member, on `PORT`, joins the group for the machine.
    let m = listener("member", dc, Listen::Member, &seen).await;
    let other = Seen::default();
    for (name, port, strict) in [("plain", PORT + 1, false), ("strict", PORT + 2, true)] {
        let (other, name) = (other.clone(), name.to_string());
        process::spawn_on(m, name.clone(), move || {
            let (other, name) = (other.clone(), name.clone());
            async move {
                let socket = UdpSocket::bind(("0.0.0.0", port)).await.unwrap();
                SockRef::from(&socket)
                    .set_multicast_all_v4(!strict)
                    .unwrap();
                loop {
                    let BufResult(res, _) = socket.recv_from(Vec::with_capacity(8)).await;
                    res.unwrap();
                    other.borrow_mut().push((name.clone(), String::new()));
                }
            }
        });
    }
    sleep(Duration::from_millis(10)).await;
    let out = sender().await;
    send(&out, (GROUP, PORT + 1), "x").await.unwrap();
    send(&out, (GROUP, PORT + 2), "x").await.unwrap();
    sleep(Duration::from_millis(10)).await;
    assert_eq!(names(&other), ["plain"]);
}

/// After leaving the group, a socket no longer receives its datagrams;
/// leaving again fails with `EADDRNOTAVAIL`, joining twice with
/// `EADDRINUSE`.
#[compio_sim::test]
async fn leaving_a_group_stops_delivery() {
    let socket = UdpSocket::bind(("0.0.0.0", PORT)).await.unwrap();
    let s = SockRef::from(&socket);
    s.join_multicast_v4(&GROUP, &Ipv4Addr::UNSPECIFIED).unwrap();
    let err = s
        .join_multicast_v4(&GROUP, &Ipv4Addr::UNSPECIFIED)
        .unwrap_err();
    assert_eq!(err.raw_os_error(), Some(libc::EADDRINUSE));
    let out = sender().await;
    send(&out, (GROUP, PORT), "in").await.unwrap();
    let BufResult(res, buf) = socket.recv_from(Vec::with_capacity(8)).await;
    res.unwrap();
    assert_eq!(buf, b"in");
    s.leave_multicast_v4(&GROUP, &Ipv4Addr::UNSPECIFIED)
        .unwrap();
    let err = s
        .leave_multicast_v4(&GROUP, &Ipv4Addr::UNSPECIFIED)
        .unwrap_err();
    assert_eq!(err.raw_os_error(), Some(libc::EADDRNOTAVAIL));
    send(&out, (GROUP, PORT), "out").await.unwrap();
    let got = compio::time::timeout(
        Duration::from_millis(100),
        socket.recv_from(Vec::with_capacity(8)),
    )
    .await;
    assert!(got.is_err(), "received after leaving");
}

/// The TTL bounds how far a datagram goes: the default 1 stays on the
/// sender's subnet (its datacenter), 2 reaches the others, and 0 only the
/// sender's machine.
#[compio_sim::test]
async fn the_ttl_bounds_the_reach() {
    let seen = Seen::default();
    let (here, there) = (machine::add_datacenter(), machine::add_datacenter());
    listener("near", here, Listen::Member, &seen).await;
    listener("far", there, Listen::Member, &seen).await;
    sleep(Duration::from_millis(10)).await;
    let out = sender().await;
    let s = SockRef::from(&out);
    assert_eq!(s.multicast_ttl_v4().unwrap(), 1);
    send(&out, (GROUP, PORT), "1").await.unwrap();
    sleep(Duration::from_millis(10)).await;
    assert_eq!(names(&seen), ["near"]);
    seen.borrow_mut().clear();
    s.set_multicast_ttl_v4(2).unwrap();
    send(&out, (GROUP, PORT), "2").await.unwrap();
    sleep(Duration::from_millis(10)).await;
    assert_eq!(names(&seen), ["far", "near"]);
    seen.borrow_mut().clear();
    s.set_multicast_ttl_v4(0).unwrap();
    send(&out, (GROUP, PORT), "0").await.unwrap();
    sleep(Duration::from_millis(10)).await;
    assert!(seen.borrow().is_empty());
}

/// `IP_MULTICAST_LOOP` decides whether the sender's own machine, the
/// sending socket included, gets a copy.
#[compio_sim::test]
async fn loop_decides_the_local_copy() {
    let socket = UdpSocket::bind(("0.0.0.0", PORT)).await.unwrap();
    let s = SockRef::from(&socket);
    s.join_multicast_v4(&GROUP, &Ipv4Addr::UNSPECIFIED).unwrap();
    assert!(s.multicast_loop_v4().unwrap());
    send(&socket, (GROUP, PORT), "looped").await.unwrap();
    let BufResult(res, buf) = socket.recv_from(Vec::with_capacity(8)).await;
    assert_eq!(
        res.unwrap().1,
        socket
            .local_addr()
            .map(|a| { SocketAddr::new(IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1)), a.port()) })
            .unwrap()
    );
    assert_eq!(buf, b"looped");
    s.set_multicast_loop_v4(false).unwrap();
    send(&socket, (GROUP, PORT), "kept").await.unwrap();
    let got = compio::time::timeout(
        Duration::from_millis(100),
        socket.recv_from(Vec::with_capacity(8)),
    )
    .await;
    assert!(got.is_err(), "looped with IP_MULTICAST_LOOP off");
}

/// Broadcast needs `SO_BROADCAST`, then reaches every machine of the
/// subnet that listens on the port; a datacenter's own broadcast address
/// reaches that datacenter.
#[compio_sim::test]
async fn broadcasts_need_permission_and_stay_on_their_subnet() {
    let seen = Seen::default();
    let (here, there) = (machine::add_datacenter(), machine::add_datacenter());
    let near = listener("near", here, Listen::Plain, &seen).await;
    let far = listener("far", there, Listen::Plain, &seen).await;
    sleep(Duration::from_millis(10)).await;
    let out = sender().await;
    let all = (Ipv4Addr::BROADCAST, PORT);
    let err = send(&out, all, "no").await.unwrap_err();
    assert_eq!(err.kind(), ErrorKind::PermissionDenied);
    let connected = sender().await;
    let err = connected.connect(all).await.unwrap_err();
    assert_eq!(err.kind(), ErrorKind::PermissionDenied);
    SockRef::from(&out).set_broadcast(true).unwrap();
    send(&out, all, "all").await.unwrap();
    sleep(Duration::from_millis(10)).await;
    assert_eq!(names(&seen), ["near"]);
    seen.borrow_mut().clear();
    let IpAddr::V4(ip) = far.ip() else {
        unreachable!()
    };
    let [a, b, ..] = ip.octets();
    send(&out, (Ipv4Addr::new(a, b, 255, 255), PORT), "there")
        .await
        .unwrap();
    sleep(Duration::from_millis(10)).await;
    assert_eq!(names(&seen), ["far"]);
    let _ = near;
}

/// Each copy goes through its own link's faults: a partition drops it, a
/// hold keeps it until the release, and loss drops copies.
#[compio_sim::test]
async fn each_copy_meets_its_links_faults() {
    let seen = Seen::default();
    let dc = machine::add_datacenter();
    let a = listener("a", dc, Listen::Member, &seen).await;
    let b = listener("b", dc, Listen::Member, &seen).await;
    sleep(Duration::from_millis(10)).await;
    let out = sender().await;
    net::partition(Group::outside(), a);
    net::hold(Group::outside(), b);
    send(&out, (GROUP, PORT), "faulty").await.unwrap();
    sleep(Duration::from_millis(10)).await;
    assert!(seen.borrow().is_empty());
    let held = net::in_flight(Group::outside(), b);
    assert_eq!(held.len(), 1);
    assert!(held[0].held && held[0].destination == Some((GROUP, PORT).into()));
    net::heal_all();
    sleep(Duration::from_millis(10)).await;
    assert_eq!(names(&seen), ["b"]);
    seen.borrow_mut().clear();
    net::set_udp_loss(1.0);
    send(&out, (GROUP, PORT), "lost").await.unwrap();
    sleep(Duration::from_millis(10)).await;
    assert!(seen.borrow().is_empty());
}

/// IPv6 multicast: members of a group on other machines receive it.
#[compio_sim::test]
async fn ipv6_members_receive() {
    let group = Ipv6Addr::new(0xff15, 0, 0, 0, 0, 0, 0, 7);
    let dc = machine::add_datacenter();
    let m = machine::add("v6", dc);
    let seen = Seen::default();
    let log = seen.clone();
    process::spawn_on(m, "v6", move || {
        let log = log.clone();
        async move {
            let socket = UdpSocket::bind(("::", PORT)).await.unwrap();
            SockRef::from(&socket).join_multicast_v6(&group, 0).unwrap();
            let BufResult(res, buf) = socket.recv_from(Vec::with_capacity(8)).await;
            res.unwrap();
            log.borrow_mut()
                .push(("v6".into(), String::from_utf8(buf).unwrap()));
        }
    });
    sleep(Duration::from_millis(10)).await;
    let out = UdpSocket::bind("[::]:0").await.unwrap();
    assert_eq!(SockRef::from(&out).multicast_hops_v6().unwrap(), 1);
    send(&out, (group, PORT), "six").await.unwrap();
    sleep(Duration::from_millis(10)).await;
    assert_eq!(*seen.borrow(), [("v6".to_string(), "six".to_string())]);
}

/// Bad memberships and options fail as on Linux.
#[compio_sim::test]
async fn bad_memberships_fail() {
    let socket = UdpSocket::bind("0.0.0.0:0").await.unwrap();
    let s = SockRef::from(&socket);
    let err = s
        .join_multicast_v4(&Ipv4Addr::new(10, 0, 0, 9), &Ipv4Addr::UNSPECIFIED)
        .unwrap_err();
    assert_eq!(err.raw_os_error(), Some(libc::EINVAL));
    let err = s.set_multicast_ttl_v4(256).unwrap_err();
    assert_eq!(err.raw_os_error(), Some(libc::EINVAL));
    let tcp = compio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let err = SockRef::from(&tcp)
        .join_multicast_v4(&GROUP, &Ipv4Addr::UNSPECIFIED)
        .unwrap_err();
    assert_eq!(err.raw_os_error(), Some(libc::EPROTO));
}
