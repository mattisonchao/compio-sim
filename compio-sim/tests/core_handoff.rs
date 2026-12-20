//! An accepted TCP socket moves to another core of its process and keeps
//! working, with `--cfg compio_sim`: as a thread-per-core server hands a
//! connection to the core that owns it.
#![cfg(all(compio_sim, target_os = "linux"))]

use std::cell::RefCell;
use std::net::SocketAddr;
use std::rc::Rc;
use std::time::Duration;

use compio::driver::ToSharedFd;
use compio::io::{AsyncReadExt, AsyncWriteExt};
use compio::net::{TcpListener, TcpStream};
use compio_sim::{machine, process, runner};
use socket2::SockRef;

/// Takes `stream` out of compio, as a socket that can cross threads.
async fn take(stream: TcpStream) -> std::net::TcpStream {
    let fd = stream.to_shared_fd();
    drop(stream);
    let socket = fd.take().await.expect("no one else takes it");
    std::net::TcpStream::from(socket)
}

/// What the core that adopted the connection saw.
#[derive(Debug, PartialEq)]
struct Seen {
    core: Option<usize>,
    local: SocketAddr,
    peer: SocketAddr,
    request: Vec<u8>,
}

#[test]
fn an_accepted_socket_moves_to_another_core_and_keeps_working() {
    runner::run("an_accepted_socket_moves_to_another_core", || async {
        let dc = machine::add_datacenter();
        let server = machine::add("server", dc);
        let seen = Rc::new(RefCell::new(Vec::new()));
        let record = seen.clone();
        process::Builder::new("server")
            .machine(server)
            .cores(2)
            .spawn(move || {
                let record = record.clone();
                async move {
                    let listener = TcpListener::bind("0.0.0.0:80").await.unwrap();
                    loop {
                        let (conn, _) = listener.accept().await.unwrap();
                        assert_eq!(compio_sim::core_index(), Some(0));
                        // The client's first bytes may already wait in the
                        // socket; they move with it.
                        let socket = take(conn).await;
                        let record = record.clone();
                        process::spawn_on_core(1, async move {
                            socket.set_nonblocking(true).unwrap();
                            // libc calls on the fd answer on this core too.
                            let named = SockRef::from(&socket).peer_addr().unwrap();
                            let mut conn = TcpStream::from_std(socket).unwrap();
                            assert_eq!(named.as_socket(), Some(conn.peer_addr().unwrap()));
                            let (_, request) = conn.read_exact(vec![0u8; 4]).await.unwrap();
                            record.borrow_mut().push(Seen {
                                core: compio_sim::core_index(),
                                local: conn.local_addr().unwrap(),
                                peer: conn.peer_addr().unwrap(),
                                request,
                            });
                            conn.write_all(b"pong".to_vec()).await.0.unwrap();
                        })
                        .detach();
                    }
                }
            });
        compio::time::sleep(Duration::from_millis(1)).await;

        let at = SocketAddr::new(server.ip(), 80);
        for _ in 0..3 {
            let mut client = TcpStream::connect(at).await.unwrap();
            client.write_all(b"ping".to_vec()).await.0.unwrap();
            let (_, reply) = client.read_exact(vec![0u8; 4]).await.unwrap();
            assert_eq!(reply, b"pong");
            let seen = seen.borrow_mut().pop().expect("core 1 answered");
            assert_eq!(
                seen,
                Seen {
                    core: Some(1),
                    local: at,
                    peer: client.local_addr().unwrap(),
                    request: b"ping".to_vec(),
                }
            );
        }
    });
}
