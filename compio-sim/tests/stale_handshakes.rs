//! A connect's handshake answers only that connect, with `--cfg
//! compio_sim`: a socket whose connect was aborted (by a shutdown) or timed
//! out can connect again, and a SYN of the first attempt that arrives late
//! doesn't complete the second. As on Linux, the late SYN-ACK matches no
//! connection, so the server's side of it is reset.
#![cfg(all(compio_sim, target_os = "linux"))]

use std::cell::RefCell;
use std::io;
use std::net::SocketAddr;
use std::rc::Rc;
use std::time::Duration;

use compio::BufResult;
use compio::io::AsyncRead;
use compio::net::{TcpListener, TcpSocket};
use compio::time::{sleep, timeout};
use compio_sim::machine::Machine;
use compio_sim::net::{self, Group};
use compio_sim::{Builder, machine, process};
use socket2::{Domain, Socket, Type};

type Log = Rc<RefCell<Vec<String>>>;

/// A server on `m`'s port 80 that accepts one connection and logs what a
/// read on it gives.
fn server(m: Machine, log: &Log) {
    let log = log.clone();
    process::spawn_on(m, "server", move || {
        let log = log.clone();
        async move {
            let listener = TcpListener::bind("0.0.0.0:80").await.unwrap();
            let (mut conn, _) = listener.accept().await.unwrap();
            let BufResult(r, _) = conn.read(Vec::with_capacity(8)).await;
            let got = match r {
                Ok(n) => format!("{} read {n}", machine::current().unwrap().name()),
                Err(e) => format!(
                    "{} errno {:?}",
                    machine::current().unwrap().name(),
                    e.raw_os_error()
                ),
            };
            log.borrow_mut().push(got);
        }
    });
}

/// Starts a connect of `socket` (through a duplicate of its fd, as compio
/// takes the socket) to `m`'s port 80.
fn attempt(socket: &Socket, m: Machine) -> compio::runtime::JoinHandle<io::Result<()>> {
    let dup = std::net::TcpStream::from(socket.try_clone().unwrap());
    let to = SocketAddr::new(m.ip(), 80);
    compio::runtime::spawn(
        async move { TcpSocket::from_std_stream(dup)?.connect(to).await.map(drop) },
    )
}

/// Connects `socket` again, to `b`, once its first attempt (to `a`, whose
/// SYN is held) failed. The second attempt waits too, its SYN held, while
/// the first one's SYN goes through and its SYN-ACK comes back.
async fn retry_and_heal(socket: &Socket, a: Machine, b: Machine, log: &Log) {
    net::partition(b, Group::outside());
    let second = attempt(socket, b);
    sleep(Duration::from_millis(100)).await;
    net::heal(a, Group::outside());
    sleep(Duration::from_millis(100)).await;
    net::heal(b, Group::outside());
    timeout(Duration::from_secs(5), second)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    sleep(Duration::from_millis(100)).await;
    assert_eq!(
        socket.peer_addr().unwrap().as_socket(),
        Some(SocketAddr::new(b.ip(), 80))
    );
    assert_eq!(
        *log.borrow(),
        [format!("a errno {:?}", Some(libc::ECONNRESET))]
    );
}

#[test]
fn a_late_syn_of_an_aborted_connect_completes_nothing() {
    Builder::new()
        .seed(0)
        .build()
        .unwrap()
        .block_on(async {
            let dc = machine::add_datacenter();
            let (a, b) = (machine::add("a", dc), machine::add("b", dc));
            let log: Log = Rc::default();
            server(a, &log);
            server(b, &log);
            sleep(Duration::from_millis(1)).await;
            net::partition(a, Group::outside());
            let socket = Socket::new(Domain::IPV4, Type::STREAM, None).unwrap();
            let first = attempt(&socket, a);
            sleep(Duration::from_millis(100)).await;
            socket.shutdown(std::net::Shutdown::Write).unwrap();
            let err = timeout(Duration::from_secs(1), first)
                .await
                .unwrap()
                .unwrap()
                .unwrap_err();
            assert_eq!(err.raw_os_error(), Some(libc::ECONNRESET));
            retry_and_heal(&socket, a, b, &log).await;
        })
        .unwrap();
}

#[test]
fn a_late_syn_of_a_timed_out_connect_completes_nothing() {
    Builder::new()
        .seed(0)
        .connect_timeout(Some(Duration::from_secs(1)))
        .build()
        .unwrap()
        .block_on(async {
            let dc = machine::add_datacenter();
            let (a, b) = (machine::add("a", dc), machine::add("b", dc));
            let log: Log = Rc::default();
            server(a, &log);
            server(b, &log);
            sleep(Duration::from_millis(1)).await;
            net::partition(a, Group::outside());
            let socket = Socket::new(Domain::IPV4, Type::STREAM, None).unwrap();
            let first = attempt(&socket, a);
            let err = timeout(Duration::from_secs(5), first)
                .await
                .unwrap()
                .unwrap()
                .unwrap_err();
            assert_eq!(err.raw_os_error(), Some(libc::ETIMEDOUT));
            retry_and_heal(&socket, a, b, &log).await;
        })
        .unwrap();
}
