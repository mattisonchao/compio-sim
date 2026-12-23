//! The getting-started skill's section "Crates written for futures or
//! tokio": a request over h2 and one over hyper between two simulated
//! machines, built with the adapters that section shows. Keep the first
//! part of this file and the snippet in `SKILL.md` the same.
#![cfg(all(compio_sim, target_os = "linux"))]

// --- The snippet in SKILL.md ---------------------------------------------

use std::future::Future;
use std::pin::Pin;

use compio::io::compat::AsyncStream;
use compio::net::TcpStream;
use tokio_util::compat::FuturesAsyncReadCompatExt;

fn tokio_io(stream: TcpStream) -> Pin<Box<impl tokio::io::AsyncRead + tokio::io::AsyncWrite>> {
    Box::pin(AsyncStream::new(stream).compat())
}

/// Runs hyper's connection tasks on compio: no `Send` needed.
#[derive(Clone, Copy)]
struct Local;

impl<F: Future + 'static> hyper::rt::Executor<F> for Local {
    fn execute(&self, task: F) {
        compio::runtime::spawn(async move {
            task.await;
        })
        .detach();
    }
}

async fn h2_client(
    stream: TcpStream,
) -> Result<h2::client::SendRequest<compio::bytes::Bytes>, h2::Error> {
    let (send, connection) = h2::client::handshake(tokio_io(stream)).await?;
    compio::runtime::spawn(async move {
        let _ = connection.await;
    })
    .detach();
    Ok(send)
}

async fn hyper_client(
    stream: TcpStream,
) -> hyper::Result<
    hyper::client::conn::http2::SendRequest<http_body_util::Full<compio::bytes::Bytes>>,
> {
    let io = hyper_util::rt::TokioIo::new(tokio_io(stream));
    let (send, connection) = hyper::client::conn::http2::handshake(Local, io).await?;
    compio::runtime::spawn(async move {
        let _ = connection.await;
    })
    .detach();
    Ok(send)
}

// --- The test ------------------------------------------------------------

use std::convert::Infallible;

use compio::bytes::Bytes;
use compio::net::TcpListener;
use compio_sim::{Builder, machine, on_fresh_thread, process};
use http::{Request, Response};
use http_body_util::{BodyExt, Full};

/// Answers one HTTP/2 request on each connection with "h2".
async fn h2_server() {
    let listener = TcpListener::bind("0.0.0.0:8080").await.unwrap();
    loop {
        let (stream, _) = listener.accept().await.unwrap();
        compio::runtime::spawn(async move {
            let mut conn = h2::server::handshake(tokio_io(stream)).await.unwrap();
            while let Some(Ok((_request, mut respond))) = conn.accept().await {
                let mut body = respond.send_response(Response::new(()), false).unwrap();
                body.send_data(Bytes::from_static(b"h2"), true).unwrap();
            }
        })
        .detach();
    }
}

/// Answers every HTTP/2 request with "hyper".
async fn hyper_server() {
    let listener = TcpListener::bind("0.0.0.0:8081").await.unwrap();
    loop {
        let (stream, _) = listener.accept().await.unwrap();
        let service = hyper::service::service_fn(|_request| async {
            Ok::<_, Infallible>(Response::new(Full::new(Bytes::from_static(b"hyper"))))
        });
        compio::runtime::spawn(async move {
            let io = hyper_util::rt::TokioIo::new(tokio_io(stream));
            let _ = hyper::server::conn::http2::Builder::new(Local)
                .serve_connection(io, service)
                .await;
        })
        .detach();
    }
}

/// Runs both requests in a simulation of `seed` and returns its trace's
/// digest.
fn requests(seed: u64) -> u64 {
    on_fresh_thread(move || {
        let mut sim = Builder::new().seed(seed).build().unwrap();
        sim.block_on(async {
            let dc = machine::add_datacenter();
            let server = machine::add("server", dc);
            process::spawn_on(server, "h2", h2_server);
            process::spawn_on(server, "hyper", hyper_server);
            compio::time::sleep(std::time::Duration::from_millis(1)).await;

            let mut h2 = h2_client(TcpStream::connect("server:8080").await.unwrap())
                .await
                .unwrap();
            let request = Request::get("http://server/").body(()).unwrap();
            let (response, _) = h2.send_request(request, true).unwrap();
            let mut body = response.await.unwrap().into_body();
            let chunk = body.data().await.unwrap().unwrap();
            assert_eq!(chunk.as_ref(), b"h2");

            let mut hyper = hyper_client(TcpStream::connect("server:8081").await.unwrap())
                .await
                .unwrap();
            let request = Request::get("http://server/")
                .body(Full::new(Bytes::new()))
                .unwrap();
            let response = hyper.send_request(request).await.unwrap();
            let body = response.into_body().collect().await.unwrap().to_bytes();
            assert_eq!(body.as_ref(), b"hyper");
        })
        .unwrap();
        sim.trace().digest()
    })
}

#[test]
fn h2_and_hyper_replay_from_the_seed() {
    for seed in 0..4 {
        assert_eq!(requests(seed), requests(seed), "seed {seed}");
    }
}
