//! Ports held by open TCP connections and by TIME_WAIT, with
//! `--cfg compio_sim`. The rules shared with the kernel are pinned by the
//! conformance suite; these tests cover what only virtual time can show.
#![cfg(all(compio_sim, target_os = "linux"))]

use std::io::ErrorKind;
use std::net::{Ipv4Addr, SocketAddr};
use std::time::Duration;

use compio::BufResult;
use compio::io::{AsyncRead, AsyncWrite, AsyncWriteExt};
use compio::net::{TcpListener, TcpSocket, TcpStream};
use compio_sim::runner::{self, Config, Test};
use compio_sim::{Builder, Error, Sim, machine, process, time};

/// A listener on a fresh loopback port, with `SO_REUSEADDR` set as given.
async fn listener(reuse_addr: bool) -> TcpListener {
    let socket = TcpSocket::new_v4().await.unwrap();
    socket.set_reuseaddr(reuse_addr).unwrap();
    socket.bind((Ipv4Addr::LOCALHOST, 0).into()).await.unwrap();
    socket.listen(16).await.unwrap()
}

/// Binds a new socket without `SO_REUSEADDR` to `addr`.
async fn bind_plain(addr: SocketAddr) -> std::io::Result<TcpSocket> {
    let socket = TcpSocket::new_v4().await.unwrap();
    socket.bind(addr).await.map(|()| socket)
}

/// Opens a connection to a listener without `SO_REUSEADDR`, closes the
/// listener and then the connection, server side first. Returns the
/// listener's address, which the server's side holds in TIME_WAIT.
async fn server_closes_first() -> SocketAddr {
    let first = listener(false).await;
    let addr = first.local_addr().unwrap();
    let mut client = TcpStream::connect(addr).await.unwrap();
    let (server, _) = first.accept().await.unwrap();
    first.close().await.unwrap();
    server.close().await.unwrap();
    let BufResult(n, _) = client.read(Vec::with_capacity(8)).await;
    assert_eq!(n.unwrap(), 0);
    client.close().await.unwrap();
    // Let the client's FIN arrive, which starts the server's TIME_WAIT.
    compio::time::sleep(Duration::from_millis(10)).await;
    addr
}

#[test]
fn time_wait_ends_after_sixty_virtual_seconds() {
    runner::run("time_wait_ends_after_sixty_virtual_seconds", || async {
        let addr = server_closes_first().await;
        let closed = time::elapsed();
        compio::time::sleep(Duration::from_secs(59)).await;
        let err = bind_plain(addr).await.unwrap_err();
        assert_eq!(err.kind(), ErrorKind::AddrInUse, "still in TIME_WAIT");
        compio::time::sleep(Duration::from_secs(2)).await;
        assert!(time::elapsed() - closed > Duration::from_secs(60));
        let again = bind_plain(addr).await.expect("TIME_WAIT is over");
        again.listen(16).await.unwrap();
    });
}

/// A test with TIME_WAIT set to `duration`.
struct WithTimeWait<F>(Option<Duration>, F);

impl<F, Fut> Test for WithTimeWait<F>
where
    F: Fn() -> Fut,
    Fut: Future<Output = ()>,
{
    fn configure(&self, builder: &mut Builder) {
        builder.time_wait(self.0);
    }

    fn run(&self, sim: &mut Sim) -> Result<(), Error> {
        sim.block_on((self.1)())
    }
}

#[test]
fn the_builder_sets_the_time_wait_duration() {
    let test = WithTimeWait(Some(Duration::from_secs(5)), || async {
        let addr = server_closes_first().await;
        let err = bind_plain(addr).await.unwrap_err();
        assert_eq!(err.kind(), ErrorKind::AddrInUse);
        compio::time::sleep(Duration::from_secs(5)).await;
        bind_plain(addr).await.expect("a 5 s TIME_WAIT is over");
    });
    Config::from_env().run_test("the_builder_sets_the_time_wait_duration", &test);
}

#[test]
fn time_wait_can_be_turned_off() {
    let test = WithTimeWait(None, || async {
        let addr = server_closes_first().await;
        bind_plain(addr).await.expect("no TIME_WAIT");

        // Open connections still hold their port.
        let first = listener(false).await;
        let addr = first.local_addr().unwrap();
        let _client = TcpStream::connect(addr).await.unwrap();
        let (_server, _) = first.accept().await.unwrap();
        first.close().await.unwrap();
        let err = bind_plain(addr).await.unwrap_err();
        assert_eq!(err.kind(), ErrorKind::AddrInUse);
    });
    Config::from_env().run_test("time_wait_can_be_turned_off", &test);
}

#[test]
fn a_restarted_server_waits_out_time_wait_it_did_not_opt_out_of() {
    runner::run(
        "a_restarted_server_waits_out_time_wait_it_did_not_opt_out_of",
        || async {
            let dc = machine::add_datacenter();
            let host = machine::add("host", dc);
            // The server sets `SO_REUSEADDR` only from its second boot on, and
            // reports whether its bind worked.
            let boots = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
            let log = boots.clone();
            let server = process::spawn_on(host, "server", move || {
                let log = log.clone();
                async move {
                    let reuse = !log.borrow().is_empty();
                    let socket = TcpSocket::new_v4().await.unwrap();
                    socket.set_reuseaddr(reuse).unwrap();
                    let bound = socket.bind("0.0.0.0:80".parse().unwrap()).await;
                    let failed = bound.is_err();
                    log.borrow_mut().push(bound.map_err(|e| e.kind()));
                    if failed {
                        std::future::pending::<()>().await;
                    }
                    let listener = socket.listen(16).await.unwrap();
                    let mut held = Vec::new();
                    loop {
                        held.push(listener.accept().await.unwrap().0);
                    }
                }
            });
            compio::time::sleep(Duration::from_millis(10)).await;
            let _client = TcpStream::connect("host:80").await.unwrap();
            compio::time::sleep(Duration::from_millis(10)).await;

            // Killing the process closes its connection first: it sits in
            // TIME_WAIT, and the first boot did not set `SO_REUSEADDR`.
            process::kill(server);
            process::restart(server);
            compio::time::sleep(Duration::from_millis(10)).await;
            assert_eq!(*boots.borrow(), [Ok(()), Err(ErrorKind::AddrInUse)]);

            // Once TIME_WAIT is over, the port is free.
            compio::time::sleep(Duration::from_secs(60)).await;
            process::restart(server);
            compio::time::sleep(Duration::from_millis(10)).await;
            assert_eq!(boots.borrow()[2], Ok(()));
        },
    );
}

#[test]
fn a_power_loss_clears_time_wait() {
    runner::run("a_power_loss_clears_time_wait", || async {
        let dc = machine::add_datacenter();
        let host = machine::add("host", dc);
        let server = process::spawn_on(host, "server", || async {
            let socket = TcpSocket::new_v4().await.unwrap();
            socket.bind("0.0.0.0:80".parse().unwrap()).await.unwrap();
            let listener = socket.listen(16).await.unwrap();
            let (conn, _) = listener.accept().await.unwrap();
            // Close the connection first, then hold on.
            conn.close().await.unwrap();
            std::future::pending::<()>().await;
        });
        compio::time::sleep(Duration::from_millis(10)).await;
        let mut client = TcpStream::connect("host:80").await.unwrap();
        let BufResult(n, _) = client.read(Vec::with_capacity(8)).await;
        assert_eq!(n.unwrap(), 0);
        client.close().await.unwrap();

        // A reboot forgets the connection in TIME_WAIT: the port is free.
        machine::reboot(host);
        assert!(process::is_alive(server));
        compio::time::sleep(Duration::from_millis(10)).await;
        TcpStream::connect("host:80")
            .await
            .expect("the server bound again");
    });
}

/// Opens a connection to a listener without `SO_REUSEADDR` and closes the
/// listener and the server's side. Returns the listener's address and the
/// client, which has seen the server's FIN and not closed yet.
async fn server_closes(addr_out: &mut Option<SocketAddr>) -> TcpStream {
    let first = listener(false).await;
    let addr = first.local_addr().unwrap();
    let mut client = TcpStream::connect(addr).await.unwrap();
    let (server, _) = first.accept().await.unwrap();
    first.close().await.unwrap();
    server.close().await.unwrap();
    let BufResult(n, _) = client.read(Vec::with_capacity(8)).await;
    assert_eq!(n.unwrap(), 0);
    *addr_out = Some(addr);
    client
}

#[test]
fn time_wait_starts_when_the_peers_fin_arrives() {
    runner::run("time_wait_starts_when_the_peers_fin_arrives", || async {
        let mut addr = None;
        let client = server_closes(&mut addr).await;
        let addr = addr.unwrap();
        // The client takes 30 s to close: until then the server's side
        // waits in FIN_WAIT, and TIME_WAIT starts only after.
        compio::time::sleep(Duration::from_secs(30)).await;
        client.close().await.unwrap();
        compio::time::sleep(Duration::from_secs(59)).await;
        let err = bind_plain(addr).await.unwrap_err();
        assert_eq!(err.kind(), ErrorKind::AddrInUse, "89 s: still in TIME_WAIT");
        compio::time::sleep(Duration::from_secs(2)).await;
        bind_plain(addr).await.expect("91 s: TIME_WAIT is over");
    });
}

#[test]
fn fin_wait_gives_up_after_sixty_seconds() {
    runner::run("fin_wait_gives_up_after_sixty_seconds", || async {
        let mut addr = None;
        let client = server_closes(&mut addr).await;
        let addr = addr.unwrap();
        compio::time::sleep(Duration::from_secs(59)).await;
        let err = bind_plain(addr).await.unwrap_err();
        assert_eq!(err.kind(), ErrorKind::AddrInUse, "still in FIN_WAIT");
        compio::time::sleep(Duration::from_secs(2)).await;
        bind_plain(addr).await.expect("FIN_WAIT timed out");
        // A FIN after that starts no TIME_WAIT.
        client.close().await.unwrap();
        compio::time::sleep(Duration::from_millis(10)).await;
        bind_plain(addr)
            .await
            .expect("no TIME_WAIT after a late FIN");
    });
}

#[test]
fn ports_in_time_wait_to_one_server_stay_free_for_another() {
    let test = WithTimeWait(Some(Duration::from_secs(3600)), || async {
        let (first, second) = (listener(false).await, listener(false).await);
        let to_first = first.local_addr().unwrap();
        // Fill every ephemeral port with a connection to `first` that the
        // client closed first, so the client's side waits in TIME_WAIT.
        let mut failed = None;
        for _ in 0..30_000 {
            let client = match TcpStream::connect(to_first).await {
                Ok(client) => client,
                Err(e) => {
                    failed = Some(e);
                    break;
                }
            };
            let (server, _) = first.accept().await.unwrap();
            client.close().await.unwrap();
            server.close().await.unwrap();
            compio::time::sleep(Duration::from_millis(5)).await;
        }
        // Linux picks a port by the whole four-tuple: a connection to
        // another server may take a port held in TIME_WAIT to `first`.
        TcpStream::connect(second.local_addr().unwrap())
            .await
            .expect("a port in TIME_WAIT to another server is free");
        // Out of ports for `first`, Linux fails a connect with EADDRNOTAVAIL.
        if let Some(e) = failed {
            assert_eq!(e.raw_os_error(), Some(libc::EADDRNOTAVAIL));
        }
    });
    Config::default().seeds(0..1).run_test(
        "ports_in_time_wait_to_one_server_stay_free_for_another",
        &test,
    );
}

/// A connection from a port the program chose to a listener, closed both
/// ways with the client's FIN first, both sockets still open: the client's
/// address is held in TIME_WAIT from then on. Returns the client, its
/// address, the server's side and the listener.
async fn closed_both_ways_client_first() -> (TcpStream, SocketAddr, TcpStream, TcpListener) {
    let l = listener(false).await;
    let probe = bind_plain((Ipv4Addr::LOCALHOST, 0).into()).await.unwrap();
    let addr = probe.local_addr().unwrap();
    drop(probe);
    let socket = bind_plain(addr).await.unwrap();
    let mut client = socket.connect(l.local_addr().unwrap()).await.unwrap();
    let (mut server, _) = l.accept().await.unwrap();
    client.shutdown().await.unwrap();
    compio::time::sleep(Duration::from_millis(10)).await;
    server.shutdown().await.unwrap();
    compio::time::sleep(Duration::from_millis(10)).await;
    (client, addr, server, l)
}

#[test]
fn a_socket_kept_open_past_its_time_wait_starts_no_other() {
    runner::run(
        "a_socket_kept_open_past_its_time_wait_starts_no_other",
        || async {
            let (client, addr, _server, _l) = closed_both_ways_client_first().await;
            compio::time::sleep(Duration::from_secs(61)).await;
            // Any bind clears the TIME_WAITs that are over.
            drop(bind_plain((Ipv4Addr::LOCALHOST, 0).into()).await.unwrap());
            // The connection's TIME_WAIT is over; closing the socket, closed
            // since, starts nothing.
            client.close().await.unwrap();
            bind_plain(addr).await.expect("nothing holds the address");
        },
    );
}

#[test]
fn closing_a_socket_closed_both_ways_sends_nothing() {
    runner::run(
        "closing_a_socket_closed_both_ways_sends_nothing",
        || async {
            // The server closes first this time, and holds its address in
            // TIME_WAIT; the client keeps bytes it never read.
            let l = listener(false).await;
            let to = l.local_addr().unwrap();
            let mut client = TcpStream::connect(to).await.unwrap();
            let (mut server, _) = l.accept().await.unwrap();
            server.write_all(b"unread".to_vec()).await.0.unwrap();
            server.shutdown().await.unwrap();
            compio::time::sleep(Duration::from_millis(10)).await;
            client.shutdown().await.unwrap();
            compio::time::sleep(Duration::from_millis(10)).await;
            server.close().await.unwrap();
            l.close().await.unwrap();
            // Closing the client sends no RST that would end the server's
            // TIME_WAIT, unread bytes or not.
            client.close().await.unwrap();
            compio::time::sleep(Duration::from_millis(10)).await;
            let err = bind_plain(to).await.unwrap_err();
            assert_eq!(err.kind(), ErrorKind::AddrInUse, "still in TIME_WAIT");
        },
    );
}
