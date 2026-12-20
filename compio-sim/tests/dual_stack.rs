//! IPv6 and dual-stack sockets on simulated machines, with `--cfg compio_sim`.
#![cfg(all(compio_sim, target_os = "linux"))]

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::time::Duration;

use compio::net::{TcpListener, TcpSocket, TcpStream, UdpSocket};
use compio_sim::{Builder, machine, process};
use socket2::SockRef;

fn run(f: impl AsyncFnOnce()) {
    Builder::new()
        .seed(0)
        .build()
        .unwrap()
        .block_on(async { f().await })
        .unwrap();
}

/// `ip` as an IPv6 socket names it: its IPv4-mapped address.
fn mapped(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V4(ip) => IpAddr::V6(ip.to_ipv6_mapped()),
        IpAddr::V6(_) => ip,
    }
}

/// Starts a process on `machine` that runs `serve` on it, and lets it start.
async fn serve_on<F, Fut>(machine: machine::Machine, serve: F)
where
    F: Fn() -> Fut + 'static,
    Fut: Future<Output = ()> + 'static,
{
    process::spawn_on(machine, "server", serve);
    compio::time::sleep(Duration::from_millis(1)).await;
}

/// Accepts connections on `listener` forever, answering each with the
/// address it saw the client at and its own local address.
async fn echo_names(listener: TcpListener) {
    loop {
        let (conn, from) = listener.accept().await.unwrap();
        assert_eq!(conn.peer_addr().unwrap(), from);
        let reply = format!("{from} {}", conn.local_addr().unwrap());
        compio::runtime::spawn(async move {
            let mut conn = conn;
            let _ = compio::io::AsyncWriteExt::write_all(&mut conn, reply.into_bytes()).await;
            let _ = compio::io::AsyncWrite::shutdown(&mut conn).await;
        })
        .detach();
    }
}

/// Connects to `addr` from `machine` and returns what [`echo_names`] says
/// and the client's own local address.
async fn names_from(machine: machine::Machine, addr: SocketAddr) -> (String, SocketAddr) {
    let (tx, rx) = std::sync::mpsc::channel();
    process::spawn_on(machine, "client", move || {
        let tx = tx.clone();
        async move {
            let mut conn = TcpStream::connect(addr).await.unwrap();
            let local = conn.local_addr().unwrap();
            let (_, buf) = compio::io::AsyncReadExt::read_to_end(&mut conn, Vec::new())
                .await
                .unwrap();
            tx.send((String::from_utf8(buf).unwrap(), local)).unwrap();
        }
    });
    loop {
        if let Ok(got) = rx.try_recv() {
            return got;
        }
        compio::time::sleep(Duration::from_millis(1)).await;
    }
}

#[test]
fn machines_have_ipv6_addresses() {
    run(async || {
        let dc = machine::add_datacenter();
        let a = machine::add("a", dc);
        let b = machine::add("b", dc);
        let dc1 = machine::add_datacenter();
        let c = machine::add("c", dc1);
        assert_eq!(a.ip6(), "fd00::1:1".parse::<Ipv6Addr>().unwrap());
        assert_eq!(b.ip6(), "fd00::2:1".parse::<Ipv6Addr>().unwrap());
        assert_eq!(c.ip6(), "fd00::1:1:1".parse::<Ipv6Addr>().unwrap());
    });
}

#[test]
fn a_machine_takes_connections_at_its_ipv6_address() {
    run(async || {
        let dc = machine::add_datacenter();
        let (server, client) = (machine::add("server", dc), machine::add("client", dc));
        let at = SocketAddr::new(IpAddr::V6(server.ip6()), 80);
        serve_on(server, move || async move {
            echo_names(TcpListener::bind(at).await.unwrap()).await;
        })
        .await;
        let (said, local) = names_from(client, at).await;
        assert_eq!(local.ip(), IpAddr::V6(client.ip6()));
        assert_eq!(said, format!("{local} {at}"));
    });
}

#[test]
fn an_ipv6_wildcard_listener_takes_both_families() {
    run(async || {
        let dc = machine::add_datacenter();
        let (server, client) = (machine::add("server", dc), machine::add("client", dc));
        serve_on(server, || async {
            let listener = TcpListener::bind("[::]:80").await.unwrap();
            echo_names(listener).await;
        })
        .await;

        // Over IPv4: the server names both ends by their mapped addresses.
        let v4 = SocketAddr::new(server.ip(), 80);
        let (said, local) = names_from(client, v4).await;
        assert_eq!(local.ip(), client.ip());
        let peer = SocketAddr::new(mapped(local.ip()), local.port());
        let own = SocketAddr::new(mapped(server.ip()), 80);
        assert_eq!(said, format!("{peer} {own}"));

        // Over IPv6.
        let v6 = SocketAddr::new(IpAddr::V6(server.ip6()), 80);
        let (said, local) = names_from(client, v6).await;
        assert_eq!(said, format!("{local} {v6}"));
    });
}

#[test]
fn an_ipv6_only_listener_leaves_ipv4_to_another_socket() {
    run(async || {
        let dc = machine::add_datacenter();
        let (server, client) = (machine::add("server", dc), machine::add("client", dc));
        serve_on(server, || async {
            let v6 = TcpSocket::new_v6().await.unwrap();
            SockRef::from(&v6).set_only_v6(true).unwrap();
            v6.bind("[::]:80".parse().unwrap()).await.unwrap();
            // Once bound, the socket's families are fixed.
            let err = SockRef::from(&v6).set_only_v6(false).unwrap_err();
            assert_eq!(err.raw_os_error(), Some(libc::EINVAL));
            let v6 = v6.listen(16).await.unwrap();
            compio::runtime::spawn(echo_names(v6)).detach();
            // IPv4 on the same port is free.
            echo_names(TcpListener::bind("0.0.0.0:80").await.unwrap()).await;
        })
        .await;
        let v4 = SocketAddr::new(server.ip(), 80);
        let (said, local) = names_from(client, v4).await;
        assert_eq!(said, format!("{local} {v4}"));
        let v6 = SocketAddr::new(IpAddr::V6(server.ip6()), 80);
        let (said, local) = names_from(client, v6).await;
        assert_eq!(said, format!("{local} {v6}"));
    });
}

#[test]
fn a_dual_stack_wildcard_holds_the_ipv4_port_too() {
    run(async || {
        let _dual = TcpListener::bind("[::]:80").await.unwrap();
        let err = TcpListener::bind("0.0.0.0:80").await.unwrap_err();
        assert_eq!(err.raw_os_error(), Some(libc::EADDRINUSE));
        let err = TcpListener::bind("127.0.0.1:80").await.unwrap_err();
        assert_eq!(err.raw_os_error(), Some(libc::EADDRINUSE));

        let _v4 = TcpListener::bind("127.0.0.1:81").await.unwrap();
        let err = TcpListener::bind("[::]:81").await.unwrap_err();
        assert_eq!(err.raw_os_error(), Some(libc::EADDRINUSE));
        // A specific IPv6 address does not clash with IPv4.
        TcpListener::bind("[::1]:81").await.unwrap();
    });
}

#[test]
fn a_dual_stack_udp_socket_talks_to_ipv4_through_mapped_addresses() {
    run(async || {
        let dc = machine::add_datacenter();
        let (server, client) = (machine::add("server", dc), machine::add("client", dc));
        // Answers each datagram with the address it came from.
        serve_on(server, || async {
            let socket = UdpSocket::bind("[::]:53").await.unwrap();
            loop {
                let compio::BufResult(res, _) = socket.recv_from(Vec::with_capacity(64)).await;
                let (_, from) = res.unwrap();
                socket
                    .send_to(from.to_string().into_bytes(), from)
                    .await
                    .unwrap();
            }
        })
        .await;
        let (tx, rx) = std::sync::mpsc::channel();
        let to = SocketAddr::new(server.ip(), 53);
        process::spawn_on(client, "client", move || {
            let tx = tx.clone();
            async move {
                let socket = UdpSocket::bind("0.0.0.0:0").await.unwrap();
                socket.send_to(b"hi".to_vec(), to).await.unwrap();
                let compio::BufResult(res, buf) = socket.recv_from(Vec::with_capacity(64)).await;
                let (n, from) = res.unwrap();
                let port = socket.local_addr().unwrap().port();
                tx.send((String::from_utf8(buf[..n].to_vec()).unwrap(), from, port))
                    .unwrap();
            }
        });
        let (said, from, port) = loop {
            if let Ok(got) = rx.try_recv() {
                break got;
            }
            compio::time::sleep(Duration::from_millis(1)).await;
        };
        // The reply comes from the server's IPv4 address, and the server saw
        // the client's IPv4 address mapped.
        assert_eq!(from, to);
        let seen = SocketAddr::new(mapped(client.ip()), port);
        assert_eq!(said, seen.to_string());
    });
}

#[test]
fn an_ipv6_socket_reaches_ipv4_at_a_mapped_address() {
    run(async || {
        let listener = TcpListener::bind("127.0.0.1:80").await.unwrap();
        let server = compio::runtime::spawn(async move { listener.accept().await.unwrap() });
        let at = SocketAddr::new(mapped(IpAddr::V4(Ipv4Addr::LOCALHOST)), 80);
        let client = TcpStream::connect(at).await.unwrap();
        let (conn, from) = server.await.unwrap();
        assert!(from.is_ipv4());
        assert_eq!(client.peer_addr().unwrap(), at);
        assert_eq!(
            conn.peer_addr().unwrap().port(),
            client.local_addr().unwrap().port()
        );
    });
}
