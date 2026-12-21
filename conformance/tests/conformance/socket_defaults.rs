//! What a new socket accepts and reports before anyone sets anything: the
//! protocols each socket type takes, and the values of options never set.

use compio_sim_conformance::conformance;
use socket2::{Domain, Protocol, Socket, Type};

conformance! {
    /// Pins: a socket takes only the protocols of its type: a stream socket with UDP, a datagram socket with TCP, an unknown protocol, and a Unix socket with any protocol fail with EPROTONOSUPPORT.
    async fn a_socket_takes_only_its_types_protocols() {
        for (domain, ty, protocol) in [
            (Domain::IPV4, Type::STREAM, Protocol::UDP),
            (Domain::IPV4, Type::DGRAM, Protocol::TCP),
            (Domain::IPV6, Type::STREAM, Protocol::UDP),
            (Domain::IPV4, Type::STREAM, Protocol::from(99)),
            (Domain::UNIX, Type::STREAM, Protocol::from(5)),
        ] {
            let err = Socket::new(domain, ty, Some(protocol)).unwrap_err();
            assert_eq!(err.raw_os_error(), Some(libc::EPROTONOSUPPORT), "{domain:?} {ty:?} {protocol:?}");
        }
        Socket::new(Domain::IPV4, Type::STREAM, Some(Protocol::TCP)).unwrap();
        Socket::new(Domain::IPV6, Type::DGRAM, Some(Protocol::UDP)).unwrap();
    }
}
