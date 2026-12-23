//! QUIC with compio-quic on the simulated network, with `--cfg compio_sim`.
#![cfg(all(compio_sim, target_os = "linux"))]
#![allow(
    clippy::disallowed_methods,
    reason = "warms up the TLS library on a real thread, outside any simulation"
)]

use std::net::SocketAddr;
use std::sync::{Arc, Once};
use std::time::{Duration, SystemTime};

use compio::bytes::Bytes;
use compio::io::AsyncWriteExt;
use compio::net::UdpSocket;
use compio::quic::{
    ClientBuilder, ClientConfig, ConnectionError, Endpoint, EndpointConfig, ServerBuilder,
    ServerConfig, TimeSource, TransportConfig, VarInt,
};
use compio_sim::net::{self, Group, Protocol, Rebinding};
use compio_sim::rand::below;
use compio_sim::runner::{Config, Test};
use compio_sim::{Builder, Sim, machine, process};

const SERVER: &str = "10.0.0.2:4433";
const CLIENT: &str = "10.0.0.1:0";

fn server_addr() -> SocketAddr {
    SERVER.parse().unwrap()
}

/// A server and a client configuration that trust a certificate made for this
/// run, so no key is ever stored.
///
/// The key is ECDSA, whose signatures take a random nonce. TLS draws it, its
/// key shares and its randoms from the OS random source, which the simulation
/// seeds, so every packet replays byte for byte.
fn configs(transport: Option<TransportConfig>, alpn: &[&str]) -> (ServerConfig, ClientConfig) {
    warm_up();
    let signing_key = rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).unwrap();
    let cert = rcgen::CertificateParams::new(vec!["localhost".into()])
        .unwrap()
        .self_signed(&signing_key)
        .unwrap();
    let cert = cert.der().clone();
    let key = signing_key.serialize_der().try_into().unwrap();
    let mut server = ServerBuilder::new_with_single_cert(vec![cert.clone()], key)
        .unwrap()
        .with_alpn_protocols(alpn)
        .build();
    server.time_source(Arc::new(VirtualSystemTime));
    let mut client = ClientBuilder::new_with_empty_roots()
        .with_custom_certificate(cert)
        .unwrap()
        .with_no_crls()
        .with_alpn_protocols(alpn)
        .build();
    if let Some(transport) = transport {
        let transport = Arc::new(transport);
        server.transport_config(transport.clone());
        client.transport_config(transport);
    }
    (server, client)
}

/// Makes one key outside any simulation, on a thread of its own, so that
/// whatever the crypto library sets up once per process on first use does
/// not happen inside whichever test runs first. The certificates come from
/// rcgen's ring backend, which draws every random value from `getrandom`,
/// so the simulation seeds them. (aws-lc on x86_64 also mixes in the CPU's
/// RDRAND, which no simulation can seed.)
fn warm_up() {
    static WARM_UP: Once = Once::new();
    WARM_UP.call_once(|| {
        compio_sim::outside_simulation(|| {
            std::thread::spawn(|| {
                rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).unwrap();
            })
            .join()
            .unwrap();
        });
    });
}

/// Wall-clock time for quinn's address-validation tokens: a fixed date plus
/// the virtual time elapsed, instead of the real clock.
struct VirtualSystemTime;

impl TimeSource for VirtualSystemTime {
    fn now(&self) -> SystemTime {
        SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000) + compio_sim::time::elapsed()
    }
}

/// An endpoint on a simulated UDP socket, with quinn-proto's generator seeded
/// from the simulation.
async fn endpoint(addr: &str, server: Option<ServerConfig>) -> Endpoint {
    let mut seed = [0; 32];
    compio_sim::rand::fill(&mut seed);
    let mut config = EndpointConfig::default();
    config.rng_seed(Some(seed));
    let socket = UdpSocket::bind(addr).await.unwrap();
    Endpoint::new(socket, config, server, None).unwrap()
}

fn random_bytes(len: usize) -> Vec<u8> {
    let mut data = vec![0; len];
    compio_sim::rand::fill(&mut data);
    data
}

/// A client and a server on two hosts complete a handshake, echo a
/// bidirectional stream, pass a unidirectional stream and a datagram, and
/// close cleanly.
#[compio_sim::test]
async fn streams_and_datagrams() {
    let (server_config, client_config) = configs(None, &[]);
    let server = endpoint(SERVER, Some(server_config)).await;
    let client = endpoint(CLIENT, None).await;
    let client_addr = client.local_addr().unwrap();

    let bi_data = random_bytes(200_000);
    let uni_data = random_bytes(50_000);

    let expected_uni = uni_data.clone();
    let server_task = compio::runtime::spawn(async move {
        let conn = server.wait_incoming().await.unwrap().await.unwrap();
        assert_eq!(conn.remote_address(), client_addr);

        let (mut send, mut recv) = conn.accept_bi().await.unwrap();
        let (n, buf) = recv.read_to_end(Vec::new()).await.unwrap();
        assert_eq!(n, 200_000);
        send.write_all(buf).await.unwrap();
        send.finish().unwrap();

        let mut uni = conn.accept_uni().await.unwrap();
        let (_, buf) = uni.read_to_end(Vec::new()).await.unwrap();
        assert_eq!(buf, expected_uni);

        let datagram = conn.recv_datagram().await.unwrap();
        conn.send_datagram(datagram).unwrap();

        match conn.closed().await {
            ConnectionError::ApplicationClosed(close) => {
                assert_eq!(close.error_code, VarInt::from_u32(7));
                assert_eq!(&close.reason[..], b"done");
            }
            e => panic!("unexpected close: {e:?}"),
        }
        // Streams keep the connection, and with it the socket, open.
        drop((send, recv, uni, conn));
        server.shutdown().await.unwrap();
    });

    let conn = client
        .connect(server_addr(), "localhost", Some(client_config))
        .unwrap()
        .await
        .unwrap();
    assert_eq!(conn.remote_address(), server_addr());

    let (mut send, mut recv) = conn.open_bi().unwrap();
    send.write_all(bi_data.clone()).await.unwrap();
    send.finish().unwrap();
    let (_, echoed) = recv.read_to_end(Vec::new()).await.unwrap();
    assert!(echoed == bi_data, "the echo differs");

    let mut uni = conn.open_uni().unwrap();
    uni.write_all(uni_data).await.unwrap();
    uni.finish().unwrap();
    // The peer reads the whole stream before it acknowledges the finish.
    uni.stopped().await.unwrap();

    conn.send_datagram(Bytes::from_static(b"ping")).unwrap();
    assert_eq!(&conn.recv_datagram().await.unwrap()[..], b"ping");

    conn.close(VarInt::from_u32(7), b"done");
    drop((send, recv, uni, conn));
    client.shutdown().await.unwrap();
    server_task.await.unwrap();
}

/// An idle connection times out after the configured virtual time.
#[compio_sim::test]
async fn idle_timeout_in_virtual_time() {
    const IDLE: Duration = Duration::from_secs(30);

    let mut transport = TransportConfig::default();
    transport.max_idle_timeout(Some(IDLE.try_into().unwrap()));
    let (server_config, client_config) = configs(Some(transport), &[]);
    let server = endpoint(SERVER, Some(server_config)).await;
    let client = endpoint(CLIENT, None).await;

    let server_task = compio::runtime::spawn(async move {
        let conn = server.wait_incoming().await.unwrap().await.unwrap();
        let err = conn.closed().await;
        drop(conn);
        server.shutdown().await.unwrap();
        err
    });

    let conn = client
        .connect(server_addr(), "localhost", Some(client_config))
        .unwrap()
        .await
        .unwrap();
    let connected = compio_sim::time::elapsed();
    assert_eq!(conn.closed().await, ConnectionError::TimedOut);
    let idle = compio_sim::time::elapsed() - connected;
    // The timer starts at the last packet, which can be a little after the
    // handshake completes on this side.
    assert!(idle >= IDLE - Duration::from_millis(100), "{idle:?}");
    assert!(idle < IDLE + Duration::from_secs(1), "{idle:?}");
    assert_eq!(server_task.await.unwrap(), ConnectionError::TimedOut);
    drop(conn);
    client.shutdown().await.unwrap();
}

/// A stream crosses a network that loses one datagram in ten: QUIC detects
/// the losses and sends the data again.
#[test]
fn streams_survive_udp_loss() {
    struct Lossy;

    impl Test for Lossy {
        fn configure(&self, builder: &mut Builder) {
            builder.udp_loss(0.1);
        }

        fn run(&self, sim: &mut Sim) -> Result<(), compio_sim::Error> {
            sim.block_on(lossy_echo())
        }
    }

    Config::from_env().run_test("streams_survive_udp_loss", &Lossy);
}

async fn lossy_echo() {
    let (server_config, client_config) = configs(None, &[]);
    let server = endpoint(SERVER, Some(server_config)).await;
    let client = endpoint(CLIENT, None).await;
    let data = random_bytes(300_000);

    let server_task = compio::runtime::spawn(async move {
        let conn = server.wait_incoming().await.unwrap().await.unwrap();
        let (mut send, mut recv) = conn.accept_bi().await.unwrap();
        let (_, buf) = recv.read_to_end(Vec::new()).await.unwrap();
        send.write_all(buf).await.unwrap();
        send.finish().unwrap();
        // With loss, the close may never arrive: the idle timeout ends the
        // connection then.
        conn.closed().await;
        drop((send, recv, conn));
        server.shutdown().await.unwrap();
    });

    let conn = client
        .connect(server_addr(), "localhost", Some(client_config))
        .unwrap()
        .await
        .unwrap();
    let (mut send, mut recv) = conn.open_bi().unwrap();
    send.write_all(data.clone()).await.unwrap();
    send.finish().unwrap();
    let (_, echoed) = recv.read_to_end(Vec::new()).await.unwrap();
    assert!(echoed == data, "the echo differs");
    assert!(
        conn.stats().path.lost_packets > 0,
        "no packet was lost: {:?}",
        conn.stats().path
    );

    conn.close(VarInt::from_u32(0), b"");
    drop((send, recv, conn));
    client.shutdown().await.unwrap();
    server_task.await.unwrap();
}

/// An HTTP/3 request and response over compio-quic's `h3` support.
#[compio_sim::test]
async fn http3_request() {
    use compio::bytes::Buf;
    use compio::quic::h3;

    // h3 draws its GREASE values from `fastrand`, which seeds itself from the
    // clock and the thread's id. Thread ids differ between runs, so seed it
    // from the simulation instead.
    fastrand::seed(compio_sim::rand::u64());
    let (server_config, client_config) = configs(None, &["h3"]);
    let server = endpoint(SERVER, Some(server_config)).await;
    let client = endpoint(CLIENT, None).await;

    let server_task = compio::runtime::spawn(async move {
        let conn = server.wait_incoming().await.unwrap().await.unwrap();
        let mut h3_conn = h3::server::builder().build::<_, Bytes>(conn).await.unwrap();
        let resolver = h3_conn.accept().await.unwrap().unwrap();
        let (request, mut stream) = resolver.resolve_request().await.unwrap();
        assert_eq!(request.uri().path(), "/hello");
        stream
            .send_response(http::Response::builder().status(200).body(()).unwrap())
            .await
            .unwrap();
        stream
            .send_data(Bytes::from_static(b"hello over h3"))
            .await
            .unwrap();
        stream.finish().await.unwrap();
        // The client closes the connection, without an error, once it has the
        // response.
        match h3_conn.accept().await {
            Ok(None) => {}
            Err(e) => assert!(e.is_h3_no_error(), "{e:?}"),
            Ok(Some(_)) => panic!("unexpected second request"),
        }
        drop((stream, h3_conn));
        server.shutdown().await.unwrap();
    });

    let conn = client
        .connect(server_addr(), "localhost", Some(client_config))
        .unwrap()
        .await
        .unwrap();
    let (mut driver, mut send_request) = h3::client::new(conn).await.unwrap();
    let driver = compio::runtime::spawn(async move { driver.wait_idle().await });

    let request = http::Request::get("https://localhost/hello")
        .body(())
        .unwrap();
    let mut stream = send_request.send_request(request).await.unwrap();
    stream.finish().await.unwrap();
    let response = stream.recv_response().await.unwrap();
    assert_eq!(response.status(), 200);
    let mut body = Vec::new();
    while let Some(mut chunk) = stream.recv_data().await.unwrap() {
        let len = chunk.remaining();
        body.extend_from_slice(&chunk.copy_to_bytes(len));
    }
    assert_eq!(body, b"hello over h3");

    // Dropping the last request sender closes the connection gracefully.
    drop((stream, send_request));
    driver.await.unwrap();
    client.shutdown().await.unwrap();
    server_task.await.unwrap();
}

/// The server answers an HTTP/3 request before the request ends: the client
/// sends one message and waits for the response headers without finishing its
/// side, as a bidirectional streaming request does.
#[compio_sim::test]
async fn http3_response_before_request_ends() {
    use compio::bytes::Buf;
    use compio::quic::h3;

    fastrand::seed(compio_sim::rand::u64());
    let (server_config, client_config) = configs(None, &["h3"]);
    let server = endpoint(SERVER, Some(server_config)).await;
    let client = endpoint(CLIENT, None).await;

    let server_task = compio::runtime::spawn(async move {
        let conn = server.wait_incoming().await.unwrap().await.unwrap();
        let mut h3_conn = h3::server::builder().build::<_, Bytes>(conn).await.unwrap();
        let resolver = h3_conn.accept().await.unwrap().unwrap();
        let (_, mut stream) = resolver.resolve_request().await.unwrap();
        let mut chunk = stream.recv_data().await.unwrap().unwrap();
        let ping = chunk.copy_to_bytes(chunk.remaining());
        stream
            .send_response(http::Response::builder().status(200).body(()).unwrap())
            .await
            .unwrap();
        stream.send_data(ping).await.unwrap();
        assert!(stream.recv_data().await.unwrap().is_none());
        stream.finish().await.unwrap();
        match h3_conn.accept().await {
            Ok(None) => {}
            Err(e) => assert!(e.is_h3_no_error(), "{e:?}"),
            Ok(Some(_)) => panic!("unexpected second request"),
        }
        drop((stream, h3_conn));
        server.shutdown().await.unwrap();
    });

    let conn = client
        .connect(server_addr(), "localhost", Some(client_config))
        .unwrap()
        .await
        .unwrap();
    let (mut driver, mut send_request) = h3::client::new(conn).await.unwrap();
    let driver = compio::runtime::spawn(async move { driver.wait_idle().await });

    let request = http::Request::post("https://localhost/echo")
        .body(())
        .unwrap();
    let mut stream = send_request.send_request(request).await.unwrap();
    stream.send_data(Bytes::from_static(b"ping")).await.unwrap();
    let start = compio_sim::time::elapsed();
    let response = stream.recv_response().await.unwrap();
    let took = compio_sim::time::elapsed() - start;
    assert!(took < Duration::from_secs(1), "the response took {took:?}");
    assert_eq!(response.status(), 200);
    let mut chunk = stream.recv_data().await.unwrap().unwrap();
    assert_eq!(chunk.copy_to_bytes(chunk.remaining()), &b"ping"[..]);
    stream.finish().await.unwrap();
    assert!(stream.recv_data().await.unwrap().is_none());

    drop((stream, send_request));
    driver.await.unwrap();
    client.shutdown().await.unwrap();
    server_task.await.unwrap();
}

/// A QUIC stream over a held link waits; its datagrams show as held, and
/// the echo arrives once the link is released.
#[compio_sim::test]
async fn a_held_link_delays_a_stream() {
    let (server_config, client_config) = configs(None, &[]);
    let m = machine::add("server", machine::add_datacenter());
    process::spawn_on(m, "server", move || {
        let config = server_config.clone();
        async move {
            let server = endpoint("0.0.0.0:4433", Some(config)).await;
            let conn = server.wait_incoming().await.unwrap().await.unwrap();
            let (mut send, mut recv) = conn.accept_bi().await.unwrap();
            let (_, buf) = recv.read_to_end(Vec::new()).await.unwrap();
            send.write_all(buf).await.unwrap();
            send.finish().unwrap();
            std::future::pending::<()>().await;
        }
    });
    compio::time::sleep(Duration::from_millis(1)).await;
    let client = endpoint("0.0.0.0:0", None).await;
    let conn = client
        .connect(
            SocketAddr::new(m.ip(), 4433),
            "localhost",
            Some(client_config),
        )
        .unwrap()
        .await
        .unwrap();

    net::hold(Group::outside(), m);
    let (mut send, mut recv) = conn.open_bi().unwrap();
    send.write_all(b"held".to_vec()).await.unwrap();
    send.finish().unwrap();
    compio::time::sleep(Duration::from_secs(2)).await;
    let flying = net::in_flight(Group::outside(), m);
    assert!(!flying.is_empty());
    assert!(flying.iter().all(|f| f.protocol == Protocol::Udp));
    assert!(flying.iter().any(|f| f.held));

    net::release(Group::outside(), m);
    let (_, echoed) = recv.read_to_end(Vec::new()).await.unwrap();
    assert_eq!(echoed, b"held");
    conn.close(VarInt::from_u32(0), b"");
    drop((send, recv, conn));
    client.shutdown().await.unwrap();
}

/// An echo server for the mixed-faults test: every bidirectional stream of
/// every connection comes back as it was sent.
async fn echo_server(config: ServerConfig) {
    let server = endpoint("0.0.0.0:4433", Some(config)).await;
    while let Some(incoming) = server.wait_incoming().await {
        compio::runtime::spawn(async move {
            let Ok(conn) = incoming.await else { return };
            while let Ok((mut send, mut recv)) = conn.accept_bi().await {
                compio::runtime::spawn(async move {
                    if let compio::BufResult(Ok(_), data) = recv.read_to_end(Vec::new()).await {
                        let _ = send.write_all(data).await;
                        let _ = send.finish();
                    }
                })
                .detach();
            }
        })
        .detach();
    }
}

/// Connects and echoes `streams` streams at once, each of up to `max`
/// bytes. Returns how many came back, each checked byte for byte, or an
/// error when the faults cut the connection.
async fn echo_session(
    client: &Endpoint,
    to: SocketAddr,
    config: ClientConfig,
    streams: usize,
    max: u64,
) -> Result<usize, String> {
    let connecting = client
        .connect(to, "localhost", Some(config))
        .map_err(|e| e.to_string())?;
    let conn = compio::time::timeout(Duration::from_secs(3), connecting)
        .await
        .map_err(|_| "connect timed out".to_string())?
        .map_err(|e| e.to_string())?;
    let tasks: Vec<_> = (0..streams)
        .map(|_| {
            let (conn, data) = (conn.clone(), random_bytes(1 + below(max) as usize));
            compio::runtime::spawn(async move {
                let (mut send, mut recv) = conn.open_bi().map_err(|e| e.to_string())?;
                send.write_all(data.clone())
                    .await
                    .0
                    .map_err(|e| e.to_string())?;
                send.finish().map_err(|e| e.to_string())?;
                let compio::BufResult(read, echoed) = recv.read_to_end(Vec::new()).await;
                read.map_err(|e| e.to_string())?;
                assert!(echoed == data, "an echo came back different");
                Ok::<_, String>(())
            })
        })
        .collect();
    let mut echoed = 0;
    for task in tasks {
        echoed += usize::from(matches!(task.await, Ok(Ok(()))));
    }
    conn.close(VarInt::from_u32(0), b"done");
    Ok(echoed)
}

/// Streams echo byte for byte while datagrams are lost, duplicated and
/// reordered, the link is cut, clogged and slowed, the client's NAT moves
/// it to a new port or address mid-connection, and the server restarts.
/// Sessions the faults cut fail cleanly, and once the network heals a new
/// session works.
#[compio_sim::test]
async fn echo_under_mixed_faults_and_nat_rebinding() {
    let mut transport = TransportConfig::default();
    transport.max_idle_timeout(Some(Duration::from_secs(5).try_into().unwrap()));
    let (server_config, client_config) = configs(Some(transport), &[]);
    let dc = machine::add_datacenter();
    let s = machine::add("server", dc);
    let server = process::spawn_on(s, "echo", move || echo_server(server_config.clone()));
    compio::time::sleep(Duration::from_millis(5)).await;
    let to = SocketAddr::new(s.ip(), 4433);
    let client = endpoint("0.0.0.0:0", None).await;
    let done = std::rc::Rc::new(std::cell::Cell::new(false));
    let chaos = compio::runtime::spawn({
        let done = done.clone();
        async move {
            while !done.get() {
                compio::time::sleep(Duration::from_millis(below(800))).await;
                let p = || below(30) as f64 / 100.0;
                match below(11) {
                    0 => net::set_udp_loss(p()),
                    1 => net::set_udp_duplication(p()),
                    2 => net::set_udp_reordering(p()),
                    3 => net::partition(Group::outside(), s),
                    4 => net::heal_all(),
                    5 => net::clog(Group::outside(), s, Duration::from_millis(below(2000))),
                    6 => net::add_latency(Group::outside(), s, Duration::from_millis(below(200))),
                    7 => net::rebind_nat(Group::outside(), Rebinding::Port),
                    8 => net::rebind_nat(Group::outside(), Rebinding::Address),
                    9 => process::restart(server),
                    _ => process::kill(server),
                }
            }
        }
    });
    for _ in 0..8 {
        compio::time::sleep(Duration::from_millis(below(1500))).await;
        let streams = 1 + below(3) as usize;
        let _ = echo_session(&client, to, client_config.clone(), streams, 20_000).await;
    }
    done.set(true);
    chaos.await.unwrap();
    net::heal_all();
    if !process::is_alive(server) {
        process::restart(server);
    }
    // Long enough for the connections the faults cut to time out.
    compio::time::sleep(Duration::from_secs(6)).await;
    let last = echo_session(&client, to, client_config, 2, 20_000).await;
    assert_eq!(last, Ok(2), "once healed, a new session echoes");
}
