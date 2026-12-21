//! How a Unix socket gets its name: bound to a path or an abstract name,
//! autobound by a `bind` that names only the family, or not at all.

use std::io::ErrorKind;

use compio_sim_conformance::conformance;
use socket2::{Domain, SockAddr, SockAddrStorage, Socket, Type};

/// The address of a Unix socket that names only the family: `bind` with it
/// asks the kernel for an abstract name.
fn family_only() -> SockAddr {
    let mut storage = SockAddrStorage::zeroed();
    // SAFETY: a zeroed storage is a valid sockaddr_storage, and its family
    // field is the first two bytes on Linux.
    #[allow(unsafe_code)]
    unsafe {
        let family = std::ptr::from_mut(&mut storage).cast::<libc::sa_family_t>();
        *family = libc::AF_UNIX as libc::sa_family_t;
        SockAddr::new(storage, size_of::<libc::sa_family_t>() as libc::socklen_t)
    }
}

conformance! {
    /// Pins: bind with only the family gives a Unix socket an abstract name of five hex digits, which a client can connect to once it listens.
    async fn a_family_only_bind_autobinds_an_abstract_name() {
        let socket = Socket::new(Domain::UNIX, Type::STREAM, None).unwrap();
        socket.bind(&family_only()).unwrap();
        let name = socket.local_addr().unwrap();
        let abstract_name = name.as_abstract_namespace().expect("an abstract name").to_vec();
        assert_eq!(abstract_name.len(), 5, "{abstract_name:?}");
        assert!(abstract_name.iter().all(u8::is_ascii_hexdigit), "{abstract_name:?}");
        socket.listen(4).unwrap();
        let client = Socket::new(Domain::UNIX, Type::STREAM, None).unwrap();
        client.connect(&name).unwrap();
        let (_server, _) = socket.accept().unwrap();
    }

    /// Pins: listen on a Unix stream socket that was never bound fails with EINVAL.
    async fn listen_on_an_unbound_unix_socket_is_invalid() {
        let socket = Socket::new(Domain::UNIX, Type::STREAM, None).unwrap();
        let err = socket.listen(4).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::InvalidInput);
    }

    /// Pins: connect on a TCP listener fails with EISCONN.
    async fn connect_on_a_listener_is_already_connected() {
        let listener = Socket::new(Domain::IPV4, Type::STREAM, None).unwrap();
        listener.bind(&std::net::SocketAddr::from((std::net::Ipv4Addr::LOCALHOST, 0)).into()).unwrap();
        listener.listen(4).unwrap();
        let addr = listener.local_addr().unwrap();
        let err = listener.connect(&addr).unwrap_err();
        assert_eq!(err.raw_os_error(), Some(libc::EISCONN));
    }
}
