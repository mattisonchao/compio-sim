//! Loopback and Unix socket traffic under a network hold. On the simulated
//! world every link between machines is held; the kernel backends have no
//! hold, so the case pins that a hold leaves traffic within one host
//! exactly as the kernel delivers it.

use std::net::Ipv4Addr;

use compio::BufResult;
use compio::fs;
use compio::io::{AsyncReadExt, AsyncWrite, AsyncWriteExt};
use compio::net::{TcpListener, TcpStream, UdpSocket, UnixListener, UnixStream};
use compio_sim_conformance::{Scratch, conformance};
use socket2::{Domain, SockAddr, Socket, Type};

const ANY_LOCAL: (Ipv4Addr, u16) = (Ipv4Addr::LOCALHOST, 0);

/// Holds every link between machines, on the simulated world only.
fn hold_everything() {
    #[cfg(compio_sim)]
    compio_sim::net::hold(compio_sim::net::Group::all(), compio_sim::net::Group::all());
}

/// Releases what [`hold_everything`] held, and checks nothing was held.
fn release_everything() {
    #[cfg(compio_sim)]
    {
        use compio_sim::net::{self, Group};
        assert!(net::in_flight(Group::all(), Group::all()).is_empty());
        net::release(Group::all(), Group::all());
    }
}

conformance! {
    /// Pins: TCP bytes and FIN over loopback arrive in order while links between machines are held.
    async fn hold_leaves_loopback_tcp() {
        hold_everything();
        let listener = TcpListener::bind(ANY_LOCAL).await.unwrap();
        let mut client = TcpStream::connect(listener.local_addr().unwrap()).await.unwrap();
        let (mut server, _) = listener.accept().await.unwrap();
        client.write_all(b"held? ").await.unwrap();
        client.write_all(b"no").await.unwrap();
        client.shutdown().await.unwrap();
        let (_, got) = server.read_to_end(Vec::new()).await.unwrap();
        assert_eq!(got, b"held? no");
        release_everything();
    }

    /// Pins: UDP datagrams over loopback arrive, one per recv, in order while links between machines are held.
    async fn hold_leaves_loopback_udp() {
        hold_everything();
        let (a, b) = (
            UdpSocket::bind(ANY_LOCAL).await.unwrap(),
            UdpSocket::bind(ANY_LOCAL).await.unwrap(),
        );
        let to = b.local_addr().unwrap();
        for msg in [&b"one"[..], b"two"] {
            a.send_to(msg.to_vec(), to).await.0.unwrap();
        }
        for msg in [&b"one"[..], b"two"] {
            let BufResult(res, buf) = b.recv_from(Vec::with_capacity(8)).await;
            assert_eq!(res.unwrap().1, a.local_addr().unwrap());
            assert_eq!(buf, msg);
        }
        release_everything();
    }

    /// Pins: a Unix socket found through its file, renamed or hard-linked, carries a stream's bytes and FIN and a datagram while links between machines are held.
    async fn hold_leaves_unix_sockets_found_through_their_files() {
        hold_everything();
        let dir = Scratch::new();
        let (bound, renamed) = (dir.join("bound"), dir.join("renamed"));
        let listener = UnixListener::bind(&bound).await.unwrap();
        fs::rename(&bound, &renamed).await.unwrap();
        let mut client = UnixStream::connect(&renamed).await.unwrap();
        let (mut server, _) = listener.accept().await.unwrap();
        client.write_all(b"held? no").await.unwrap();
        client.shutdown().await.unwrap();
        let (_, got) = server.read_to_end(Vec::new()).await.unwrap();
        assert_eq!(got, b"held? no");

        let (dgram, linked) = (dir.join("dgram"), dir.join("linked"));
        let receiver = Socket::new(Domain::UNIX, Type::DGRAM, None).unwrap();
        receiver.bind(&SockAddr::unix(&dgram).unwrap()).unwrap();
        fs::hard_link(&dgram, &linked).await.unwrap();
        let sender = Socket::new(Domain::UNIX, Type::DGRAM, None).unwrap();
        assert_eq!(sender.send_to(b"x", &SockAddr::unix(&linked).unwrap()).unwrap(), 1);
        let mut buf = [std::mem::MaybeUninit::uninit(); 4];
        assert_eq!(receiver.recv(&mut buf).unwrap(), 1);
        release_everything();
    }
}
