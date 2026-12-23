//! Name resolution semantics.

use std::io::ErrorKind;
use std::net::Ipv4Addr;

use compio::net::{TcpListener, TcpStream, ToSocketAddrsAsync};
use compio_sim_conformance::conformance;

conformance! {
    /// Pins: "localhost" resolves to at least one address, all loopback, keeping the port.
    async fn localhost_resolves_to_loopback() {
        let addrs: Vec<_> = ("localhost", 4242).to_socket_addrs_async().await.unwrap().collect();
        assert!(!addrs.is_empty());
        for a in addrs {
            assert!(a.ip().is_loopback(), "{a}");
            assert_eq!(a.port(), 4242);
        }
    }

    /// Pins: a "host:port" string with an IP literal parses without lookup.
    async fn ip_literal_string() {
        let addrs: Vec<_> = "127.0.0.1:80".to_socket_addrs_async().await.unwrap().collect();
        assert_eq!(addrs, vec![(Ipv4Addr::LOCALHOST, 80).into()]);
    }

    /// Pins: a string without a port is rejected with InvalidInput.
    async fn missing_port_is_invalid_input() {
        let err = "localhost".to_socket_addrs_async().await.unwrap_err();
        assert_eq!(err.kind(), ErrorKind::InvalidInput);
    }

    /// Pins: bind and connect accept "localhost:port" and reach each other.
    async fn bind_and_connect_by_name() {
        let listener = TcpListener::bind("localhost:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let client = TcpStream::connect(("localhost", port)).await.unwrap();
        let (_server, from) = listener.accept().await.unwrap();
        assert_eq!(from, client.local_addr().unwrap());
    }

    /// Pins: a name is looked up whatever its case, and a name ending in a dot is the same absolute name: "localhost." and "LOCALHOST" reach a listener on 127.0.0.1 as "localhost" does.
    async fn a_trailing_dot_and_case_name_the_same_host() {
        let l = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let port = l.local_addr().unwrap().port();
        for name in ["localhost", "localhost.", "LOCALHOST"] {
            TcpStream::connect(format!("{name}:{port}")).await.unwrap();
        }
    }
}
