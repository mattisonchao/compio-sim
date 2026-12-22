//! TCP self-connect: a socket whose SYN reaches itself, which Linux takes
//! as a simultaneous open, so the connect succeeds with no listener.

use std::io::{Read, Write};
use std::mem::MaybeUninit;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, Shutdown, SocketAddr};
use std::time::Duration;

use compio::time::sleep;
use compio_sim_conformance::conformance;
use socket2::{Domain, SockAddr, Socket, Type};

fn name(socket: &Socket) -> SocketAddr {
    socket.local_addr().unwrap().as_socket().unwrap()
}

fn peer(socket: &Socket) -> SocketAddr {
    socket.peer_addr().unwrap().as_socket().unwrap()
}

/// A TCP socket on `ip`, at a port the system picks, connected to its own
/// address.
fn self_connected(ip: IpAddr) -> Socket {
    let domain = if ip.is_ipv4() {
        Domain::IPV4
    } else {
        Domain::IPV6
    };
    let s = Socket::new(domain, Type::STREAM, None).unwrap();
    s.bind(&SockAddr::from(SocketAddr::new(ip, 0))).unwrap();
    s.connect(&s.local_addr().unwrap()).unwrap();
    s
}

/// Everything that waits to be read on `s`, without blocking: a read may
/// return part of it.
fn ready(s: &Socket) -> Vec<u8> {
    s.set_nonblocking(true).unwrap();
    let mut got = Vec::new();
    loop {
        let mut buf = [MaybeUninit::new(0u8); 16];
        match s.recv(&mut buf) {
            // SAFETY: recv filled the first `n` bytes.
            #[allow(unsafe_code)]
            Ok(n) if n > 0 => got.extend(buf[..n].iter().map(|b| unsafe { b.assume_init() })),
            Ok(_) => return got,
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => return got,
            Err(e) => panic!("recv: {e}"),
        }
    }
}

conformance! {
    /// Pins: a TCP socket that connects to its own address (127.0.0.1 or ::1) is connected to itself, with no listener: its peer is its own name, it reads what it writes, and after it shuts down writing it reads the end of the stream.
    async fn a_tcp_socket_connects_to_itself() {
        for ip in [IpAddr::V4(Ipv4Addr::LOCALHOST), IpAddr::V6(Ipv6Addr::LOCALHOST)] {
            let mut s = self_connected(ip);
            assert_eq!(peer(&s), name(&s));
            s.write_all(b"ping").unwrap();
            sleep(Duration::from_millis(20)).await;
            assert_eq!(ready(&s), b"ping");
            s.shutdown(Shutdown::Write).unwrap();
            sleep(Duration::from_millis(20)).await;
            s.set_nonblocking(false).unwrap();
            assert_eq!(s.read(&mut [0; 4]).unwrap(), 0);
        }
    }

    /// Pins: a TCP socket bound to the wildcard address that connects to its own port on loopback meets itself too, now named by the loopback address.
    async fn a_tcp_socket_on_the_wildcard_connects_to_its_own_port() {
        let s = Socket::new(Domain::IPV4, Type::STREAM, None).unwrap();
        s.bind(&SockAddr::from(SocketAddr::from((Ipv4Addr::UNSPECIFIED, 0)))).unwrap();
        let port = name(&s).port();
        s.connect(&SockAddr::from(SocketAddr::from((Ipv4Addr::LOCALHOST, port)))).unwrap();
        assert_eq!(name(&s), SocketAddr::from((Ipv4Addr::LOCALHOST, port)));
        assert_eq!(peer(&s), name(&s));
    }
}
