//! `shutdown` on a Unix socket: unlike an IP socket's, it succeeds in any
//! state, and Linux keeps what it shut.

use std::net::Shutdown;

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

/// A Unix socket of type `ty` with an abstract name.
fn named(ty: Type) -> Socket {
    let s = Socket::new(Domain::UNIX, ty, None).unwrap();
    s.bind(&family_only()).unwrap();
    s
}

conformance! {
    /// Pins: shutdown succeeds on a Unix stream or datagram socket that never connected, for each direction, and on a Unix listener's write side.
    async fn an_unconnected_unix_socket_shuts_down() {
        for ty in [Type::STREAM, Type::DGRAM] {
            for how in [Shutdown::Read, Shutdown::Write, Shutdown::Both] {
                let s = Socket::new(Domain::UNIX, ty, None).unwrap();
                s.shutdown(how).unwrap();
                named(ty).shutdown(how).unwrap();
            }
        }
        let listener = named(Type::STREAM);
        listener.listen(4).unwrap();
        listener.shutdown(Shutdown::Write).unwrap();
    }

    /// Pins: a Unix datagram socket shut down for writing fails every later send with EPIPE, whether it had a peer or not, and the shutdown outlasts a connect.
    async fn a_unix_datagram_socket_shut_for_writing_cannot_send() {
        let peer = named(Type::DGRAM);
        let to = peer.local_addr().unwrap();
        let s = Socket::new(Domain::UNIX, Type::DGRAM, None).unwrap();
        s.shutdown(Shutdown::Write).unwrap();
        assert_eq!(s.send_to(b"x", &to).unwrap_err().raw_os_error(), Some(libc::EPIPE));
        s.connect(&to).unwrap();
        assert_eq!(s.send(b"x").unwrap_err().raw_os_error(), Some(libc::EPIPE));

        let s = Socket::new(Domain::UNIX, Type::DGRAM, None).unwrap();
        s.connect(&to).unwrap();
        s.shutdown(Shutdown::Write).unwrap();
        assert_eq!(s.send(b"x").unwrap_err().raw_os_error(), Some(libc::EPIPE));
    }
}
