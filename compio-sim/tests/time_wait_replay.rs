//! Seeded replay tests for how long closed TCP connections hold their port,
//! under network faults, with `--cfg compio_sim`. Run them over many seeds
//! with `just sim-test`; each seed draws its own fault timing.
#![cfg(all(compio_sim, target_os = "linux"))]

use std::cell::Cell;
use std::io::ErrorKind;
use std::net::{Ipv4Addr, SocketAddr};
use std::rc::Rc;
use std::time::Duration;

use compio::BufResult;
use compio::io::AsyncRead;
use compio::net::{TcpListener, TcpSocket, TcpStream};
use compio::time::sleep;
use compio_sim::machine::Machine;
use compio_sim::net::{self, Group};
use compio_sim::{machine, process, rand, runner, time};

const PORT: u16 = 80;

/// Binds port `port` on `machine`, in a short-lived process there, and
/// reports how it went.
async fn bind_on(machine: Machine, port: u16) -> Result<(), ErrorKind> {
    let result = Rc::new(Cell::new(None));
    let out = result.clone();
    process::spawn_on(machine, "probe", move || {
        let out = out.clone();
        async move {
            let socket = TcpSocket::new_v4().await.unwrap();
            let bound = socket
                .bind(SocketAddr::from((Ipv4Addr::UNSPECIFIED, port)))
                .await;
            out.set(Some(bound.map_err(|e| e.kind())));
        }
    });
    sleep(Duration::from_millis(5)).await;
    result.get().expect("the probe ran")
}

/// Starts a server on a new machine that accepts one connection on port
/// 80, closes its listener, and closes the connection first after 100 ms.
/// Returns the machine and when the server closed (zero until then).
async fn server_that_closes_first() -> (Machine, Rc<Cell<Duration>>) {
    let server = machine::add("server", machine::add_datacenter());
    let closed = Rc::new(Cell::new(Duration::ZERO));
    let at = closed.clone();
    process::spawn_on(server, "server", move || {
        let at = at.clone();
        async move {
            let listener = TcpListener::bind((Ipv4Addr::UNSPECIFIED, PORT))
                .await
                .unwrap();
            let (conn, _) = listener.accept().await.unwrap();
            listener.close().await.unwrap();
            sleep(Duration::from_millis(100)).await;
            conn.close().await.unwrap();
            at.set(time::elapsed());
            std::future::pending::<()>().await;
        }
    });
    sleep(Duration::from_millis(5)).await;
    (server, closed)
}

/// Reads until the end of the stream.
async fn read_eof(client: &mut TcpStream) {
    let BufResult(n, _) = client.read(Vec::with_capacity(8)).await;
    assert_eq!(n.unwrap(), 0, "the server's FIN arrives");
}

/// Sleeps until `at` in virtual time.
async fn sleep_until(at: Duration) {
    sleep(at.saturating_sub(time::elapsed())).await;
}

#[test]
fn a_partition_delays_time_wait_until_the_peers_fin() {
    runner::run(
        "a_partition_delays_time_wait_until_the_peers_fin",
        || async {
            let (server, closed) = server_that_closes_first().await;
            let mut client = TcpStream::connect(("server", PORT)).await.unwrap();
            // The server's FIN, and the client's answer, wait for the heal.
            net::partition(Group::outside(), server);
            let heal_after = Duration::from_secs(rand::range(1..50));
            sleep(Duration::from_millis(200)).await;
            assert_ne!(closed.get(), Duration::ZERO, "the server closed");
            assert_eq!(
                bind_on(server, PORT).await,
                Err(ErrorKind::AddrInUse),
                "held in FIN_WAIT"
            );
            sleep_until(closed.get() + heal_after).await;
            assert_eq!(bind_on(server, PORT).await, Err(ErrorKind::AddrInUse));

            net::heal_all();
            read_eof(&mut client).await;
            client.close().await.unwrap();
            let fin_sent = time::elapsed();
            // TIME_WAIT counts from the client's FIN, not from the close.
            sleep_until(fin_sent + Duration::from_secs(59)).await;
            assert_eq!(
                bind_on(server, PORT).await,
                Err(ErrorKind::AddrInUse),
                "still in TIME_WAIT"
            );
            sleep_until(fin_sent + Duration::from_secs(61)).await;
            assert_eq!(bind_on(server, PORT).await, Ok(()), "TIME_WAIT is over");
        },
    );
}

#[test]
fn fin_wait_gives_up_behind_a_long_partition() {
    runner::run("fin_wait_gives_up_behind_a_long_partition", || async {
        let (server, closed) = server_that_closes_first().await;
        let mut client = TcpStream::connect(("server", PORT)).await.unwrap();
        net::partition(Group::outside(), server);
        let heal_after = Duration::from_secs(rand::range(62..180));
        sleep(Duration::from_millis(200)).await;
        let closed = closed.get();
        assert_ne!(closed, Duration::ZERO, "the server closed");

        sleep_until(closed + Duration::from_secs(59)).await;
        assert_eq!(bind_on(server, PORT).await, Err(ErrorKind::AddrInUse));
        // No FIN came back within FIN_WAIT's limit: the port is free while
        // the partition lasts.
        sleep_until(closed + Duration::from_secs(61)).await;
        assert_eq!(bind_on(server, PORT).await, Ok(()), "FIN_WAIT gave up");

        // A FIN that arrives after that starts no TIME_WAIT.
        sleep_until(closed + heal_after).await;
        net::heal_all();
        read_eof(&mut client).await;
        client.close().await.unwrap();
        sleep(Duration::from_millis(50)).await;
        assert_eq!(bind_on(server, PORT).await, Ok(()), "no TIME_WAIT");
    });
}

#[test]
fn an_explicitly_bound_client_holds_its_port_through_time_wait() {
    runner::run(
        "an_explicitly_bound_client_holds_its_port_through_time_wait",
        || async {
            let server = machine::add("server", machine::add_datacenter());
            process::spawn_on(server, "server", || async {
                let listener = TcpListener::bind((Ipv4Addr::UNSPECIFIED, PORT))
                    .await
                    .unwrap();
                loop {
                    let (mut conn, _) = listener.accept().await.unwrap();
                    compio::runtime::spawn(async move {
                        // Close once the client has.
                        let BufResult(_, _) = conn.read(Vec::with_capacity(8)).await;
                        conn.close().await.unwrap();
                    })
                    .detach();
                }
            });
            sleep(Duration::from_millis(5)).await;
            // Each seed draws its own extra latency towards the server.
            let extra = Duration::from_millis(rand::range(1..500));
            net::add_latency(Group::outside(), server, extra);

            let port: u16 = 40_000 + u16::try_from(rand::below(1000)).unwrap();
            let local = SocketAddr::from((Ipv4Addr::UNSPECIFIED, port));
            let socket = TcpSocket::new_v4().await.unwrap();
            socket.bind(local).await.unwrap();
            let server_addr = SocketAddr::new(server.ip(), PORT);
            let client = socket.connect(server_addr).await.unwrap();

            let again = TcpSocket::new_v4().await.unwrap();
            assert_eq!(
                again.bind(local).await.unwrap_err().kind(),
                ErrorKind::AddrInUse,
                "the open connection holds the port"
            );

            // The client closes first; TIME_WAIT starts when the server's
            // FIN comes back, after the extra latency.
            let closed = time::elapsed();
            client.close().await.unwrap();
            sleep_until(closed + Duration::from_secs(60)).await;
            let again = TcpSocket::new_v4().await.unwrap();
            assert_eq!(
                again.bind(local).await.unwrap_err().kind(),
                ErrorKind::AddrInUse,
                "still in TIME_WAIT 60 s after the close"
            );
            sleep_until(closed + Duration::from_secs(62)).await;
            TcpSocket::new_v4()
                .await
                .unwrap()
                .bind(local)
                .await
                .expect("TIME_WAIT is over");
        },
    );
}
