//! What a killed process leaves of its sockets, with `--cfg compio_sim`: the
//! OS closes them as Linux closes a killed process's fds (checked on Linux
//! 6.18 with a child killed by SIGKILL). A connection with unread data is
//! reset, a listener resets the connections it queued and frees its port,
//! a connection the kill closed first holds its port in TIME_WAIT, a Unix
//! stream peer with unread data reports ECONNRESET, and a UDP peer gone
//! draws ECONNREFUSED.
#![cfg(all(compio_sim, target_os = "linux"))]

use std::cell::RefCell;
use std::io;
use std::net::SocketAddr;
use std::rc::Rc;
use std::time::Duration;

use compio::BufResult;
use compio::io::{AsyncRead, AsyncWrite, AsyncWriteExt};
use compio::net::{TcpListener, TcpSocket, TcpStream, UdpSocket, UnixListener, UnixStream};
use compio::time::sleep;
use compio_sim::{Builder, Sim, machine, process};

fn sim(seed: u64) -> Sim {
    Builder::new().seed(seed).build().unwrap()
}

type Log = Rc<RefCell<Vec<String>>>;

fn errno<T>(r: io::Result<T>) -> String {
    match r {
        Ok(_) => "ok".into(),
        Err(e) => format!("errno {:?}", e.raw_os_error()),
    }
}

async fn read(s: &mut impl AsyncRead) -> String {
    let BufResult(r, _) = s.read(Vec::with_capacity(8)).await;
    match r {
        Ok(n) => format!("ok {n}"),
        Err(e) => format!("errno {:?}", e.raw_os_error()),
    }
}

async fn write(s: &mut impl AsyncWrite) -> String {
    let BufResult(r, _) = s.write(b"x".to_vec()).await;
    errno(r)
}

#[test]
fn a_killed_peer_with_unread_data_resets_the_connection() {
    sim(0)
        .block_on(async {
            let host = machine::add("host", machine::add_datacenter());
            let server = process::spawn_on(host, "server", || async {
                let listener = TcpListener::bind("0.0.0.0:80").await.unwrap();
                let (conn, _) = listener.accept().await.unwrap();
                let _keep = conn;
                std::future::pending::<()>().await;
            });
            sleep(Duration::from_millis(10)).await;
            let mut client = TcpStream::connect("host:80").await.unwrap();
            client.write_all(b"data".to_vec()).await.0.unwrap();
            sleep(Duration::from_millis(50)).await;
            process::kill(server);
            sleep(Duration::from_millis(50)).await;
            assert_eq!(
                read(&mut client).await,
                format!("errno {:?}", Some(libc::ECONNRESET))
            );
            assert_eq!(
                write(&mut client).await,
                format!("errno {:?}", Some(libc::EPIPE))
            );
        })
        .unwrap();
}

#[test]
fn a_killed_listener_resets_what_it_queued_and_frees_its_port() {
    sim(0)
        .block_on(async {
            let host = machine::add("host", machine::add_datacenter());
            let server = process::spawn_on(host, "server", || async {
                let listener = TcpListener::bind("0.0.0.0:80").await.unwrap();
                let _keep = listener;
                std::future::pending::<()>().await;
            });
            sleep(Duration::from_millis(10)).await;
            let mut client = TcpStream::connect("host:80").await.unwrap();
            process::kill(server);
            sleep(Duration::from_millis(50)).await;
            assert_eq!(
                read(&mut client).await,
                format!("errno {:?}", Some(libc::ECONNRESET))
            );
            let log: Log = Rc::default();
            let l = log.clone();
            process::spawn_on(host, "again", move || {
                let l = l.clone();
                async move {
                    let got = errno(TcpListener::bind("0.0.0.0:80").await);
                    l.borrow_mut().push(got);
                }
            });
            sleep(Duration::from_millis(10)).await;
            assert_eq!(*log.borrow(), ["ok"]);
        })
        .unwrap();
}

#[test]
fn a_connection_a_kill_closed_first_holds_its_port() {
    sim(0)
        .block_on(async {
            let dc = machine::add_datacenter();
            let (server_host, client_host) =
                (machine::add("server", dc), machine::add("client", dc));
            let log: Log = Rc::default();
            let l = log.clone();
            process::spawn_on(server_host, "server", move || {
                let l = l.clone();
                async move {
                    let listener = TcpListener::bind("0.0.0.0:80").await.unwrap();
                    let (mut conn, _) = listener.accept().await.unwrap();
                    // The client was killed: its FIN arrives, and this side
                    // closes after it.
                    let got = read(&mut conn).await;
                    l.borrow_mut().push(got);
                }
            });
            sleep(Duration::from_millis(10)).await;
            let port: Rc<RefCell<Option<SocketAddr>>> = Rc::default();
            let p = port.clone();
            let client = process::spawn_on(client_host, "client", move || {
                let p = p.clone();
                async move {
                    let conn = TcpStream::connect("server:80").await.unwrap();
                    *p.borrow_mut() = Some(conn.local_addr().unwrap());
                    let _keep = conn;
                    std::future::pending::<()>().await;
                }
            });
            sleep(Duration::from_millis(50)).await;
            process::kill(client);
            sleep(Duration::from_millis(50)).await;
            let addr = port.borrow().expect("connected");
            let l = log.clone();
            process::spawn_on(client_host, "again", move || {
                let l = l.clone();
                async move {
                    let socket = TcpSocket::new_v4().await.unwrap();
                    let got = errno(socket.bind(addr).await);
                    l.borrow_mut().push(got);
                }
            });
            sleep(Duration::from_millis(10)).await;
            assert_eq!(
                *log.borrow(),
                [
                    "ok 0".to_owned(),
                    format!("errno {:?}", Some(libc::EADDRINUSE))
                ]
            );
        })
        .unwrap();
}

#[test]
fn a_killed_unix_peer_with_unread_data_reports_a_reset() {
    sim(0)
        .block_on(async {
            let host = machine::add("host", machine::add_datacenter());
            compio_sim::fs::Disk::from_machine(host)
                .create_dir_all("/run")
                .unwrap();
            let server = process::spawn_on(host, "server", || async {
                let listener = UnixListener::bind("/run/sock").await.unwrap();
                let (conn, _) = listener.accept().await.unwrap();
                let _keep = (listener, conn);
                std::future::pending::<()>().await;
            });
            let log: Log = Rc::default();
            let l = log.clone();
            let client = process::spawn_on(host, "client", move || {
                let l = l.clone();
                async move {
                    sleep(Duration::from_millis(10)).await;
                    let mut c = UnixStream::connect("/run/sock").await.unwrap();
                    c.write_all(b"q".to_vec()).await.0.unwrap();
                    sleep(Duration::from_millis(100)).await;
                    let got = read(&mut c).await;
                    l.borrow_mut().push(got);
                    let got = write(&mut c).await;
                    l.borrow_mut().push(got);
                }
            });
            sleep(Duration::from_millis(50)).await;
            process::kill(server);
            sleep(Duration::from_millis(200)).await;
            let _ = client;
            assert_eq!(
                *log.borrow(),
                [
                    format!("errno {:?}", Some(libc::ECONNRESET)),
                    format!("errno {:?}", Some(libc::EPIPE))
                ]
            );
        })
        .unwrap();
}

#[test]
fn a_killed_udp_peer_draws_a_refusal() {
    sim(0)
        .block_on(async {
            let host = machine::add("host", machine::add_datacenter());
            let server = process::spawn_on(host, "server", || async {
                let socket = UdpSocket::bind("0.0.0.0:53").await.unwrap();
                let _keep = socket;
                std::future::pending::<()>().await;
            });
            sleep(Duration::from_millis(10)).await;
            let client = UdpSocket::bind("0.0.0.0:0").await.unwrap();
            client.connect("host:53").await.unwrap();
            process::kill(server);
            sleep(Duration::from_millis(10)).await;
            assert_eq!(errno(client.send(b"x".to_vec()).await.0), "ok");
            sleep(Duration::from_millis(50)).await;
            let BufResult(r, _) = client.recv(Vec::with_capacity(8)).await;
            assert_eq!(errno(r), format!("errno {:?}", Some(libc::ECONNREFUSED)));
        })
        .unwrap();
}
