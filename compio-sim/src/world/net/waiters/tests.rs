use std::time::Duration;

use compio::BufResult;
use compio::io::{AsyncReadExt, AsyncWriteExt};
use compio::net::{TcpListener, TcpStream};
use compio::runtime::spawn;
use compio::time::{sleep, timeout};

use crate::Builder;
use crate::context;

/// The ops the index still holds: (in the main map, in the spill list).
fn indexed() -> (usize, usize) {
    let world = context::with(|shared| shared.world());
    world.with_state(|st| (st.net.waiting.len(), st.net.waiting_more.len()))
}

#[test]
fn the_index_is_empty_once_nothing_waits() {
    const CONNECTIONS: usize = 40;
    let mut sim = Builder::new().seed(7).build().expect("a simulation");
    sim.block_on(async {
        let listener = TcpListener::bind("10.0.0.2:80").await.expect("bind");
        // Accepts that time out: each one is cancelled while it waits.
        for _ in 0..5 {
            let accept = listener.accept();
            assert!(timeout(Duration::from_millis(1), accept).await.is_err());
        }
        let server = spawn(async move {
            for _ in 0..CONNECTIONS {
                // Each accept waits: its client connects only later.
                let (mut stream, _) = listener.accept().await.expect("accept");
                // So does each read, until the client writes.
                let BufResult(res, buf) = stream.read_exact(vec![0; 4]).await;
                res.expect("read");
                let BufResult(res, _) = stream.write_all(buf).await;
                res.expect("write");
            }
        });
        for _ in 0..CONNECTIONS {
            sleep(Duration::from_millis(1)).await;
            let mut stream = TcpStream::connect("10.0.0.2:80").await.expect("connect");
            sleep(Duration::from_millis(1)).await;
            let BufResult(res, _) = stream.write_all(b"ping".to_vec()).await;
            res.expect("write");
            let BufResult(res, _) = stream.read_exact(vec![0; 4]).await;
            res.expect("read");
        }
        server.await.expect("server");
        assert_eq!(indexed(), (0, 0), "every waiting op left the index");
    })
    .expect("the run");
}
