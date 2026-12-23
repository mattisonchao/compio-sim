//! Which options a socket takes, by its family and type, and the values
//! Linux keeps: the option levels a socket lacks, the multicast options a
//! TCP socket refuses, the ECN bits TCP keeps out of its TOS, and the
//! defaults of options never set.

use std::os::fd::AsRawFd;

use compio_sim_conformance::conformance;
use socket2::{Domain, Socket, Type};

fn errno() -> i32 {
    std::io::Error::last_os_error().raw_os_error().unwrap_or(0)
}

/// The int value of option `name` at `level` of `s`, or the errno.
fn get(s: &Socket, level: i32, name: i32) -> Result<i32, i32> {
    let mut value: i32 = -1;
    let mut len = size_of::<i32>() as libc::socklen_t;
    // SAFETY: a plain getsockopt into a local int.
    #[allow(unsafe_code)]
    let r = unsafe {
        libc::getsockopt(
            s.as_raw_fd(),
            level,
            name,
            (&raw mut value).cast(),
            &raw mut len,
        )
    };
    if r == 0 { Ok(value) } else { Err(errno()) }
}

/// Set option `name` at `level` of `s` to the int `value`, or the errno.
fn set(s: &Socket, level: i32, name: i32, value: i32) -> Result<(), i32> {
    let len = size_of::<i32>() as libc::socklen_t;
    // SAFETY: a plain setsockopt from a local int.
    #[allow(unsafe_code)]
    let r = unsafe { libc::setsockopt(s.as_raw_fd(), level, name, (&raw const value).cast(), len) };
    if r == 0 { Ok(()) } else { Err(errno()) }
}

fn socket(domain: Domain, ty: Type) -> Socket {
    Socket::new(domain, ty, None).unwrap()
}

conformance! {
    /// Pins: a Unix socket fails every option level but SOL_SOCKET with EOPNOTSUPP; a UDP socket has no TCP level and a TCP socket no UDP level: setting fails with ENOPROTOOPT, getting with EOPNOTSUPP on IPv4 and ENOPROTOOPT on IPv6.
    async fn a_socket_has_only_its_own_option_levels() {
        let levels = [
            (libc::IPPROTO_IP, libc::IP_TOS),
            (libc::IPPROTO_IPV6, libc::IPV6_TCLASS),
            (libc::IPPROTO_TCP, libc::TCP_NODELAY),
            (libc::SOL_UDP, libc::UDP_CORK),
        ];
        for ty in [Type::STREAM, Type::DGRAM] {
            let unix = socket(Domain::UNIX, ty);
            for (level, name) in levels {
                assert_eq!(get(&unix, level, name), Err(libc::EOPNOTSUPP), "{level} {name}");
                assert_eq!(set(&unix, level, name, 1), Err(libc::EOPNOTSUPP), "{level} {name}");
            }
            assert_eq!(set(&unix, libc::SOL_SOCKET, libc::SO_SNDBUF, 4096), Ok(()));
        }
        let missing = [
            (Domain::IPV4, Type::DGRAM, libc::IPPROTO_TCP, libc::TCP_NODELAY, libc::EOPNOTSUPP),
            (Domain::IPV6, Type::DGRAM, libc::IPPROTO_TCP, libc::TCP_NODELAY, libc::ENOPROTOOPT),
            (Domain::IPV4, Type::STREAM, libc::SOL_UDP, libc::UDP_CORK, libc::EOPNOTSUPP),
            (Domain::IPV6, Type::STREAM, libc::SOL_UDP, libc::UDP_CORK, libc::ENOPROTOOPT),
        ];
        for (domain, ty, level, name, on_get) in missing {
            let s = socket(domain, ty);
            assert_eq!(get(&s, level, name), Err(on_get), "{domain:?} {ty:?} {level}");
            assert_eq!(set(&s, level, name, 1), Err(libc::ENOPROTOOPT), "{domain:?} {ty:?}");
        }
    }

    /// Pins: a TCP socket refuses the multicast TTL and interface with EINVAL (IPv4 and IPv6 sockets) and the IPv6 multicast hop limit and interface with ENOPROTOOPT, and keeps their defaults; the multicast loop it takes.
    async fn a_tcp_socket_refuses_multicast_options() {
        for domain in [Domain::IPV4, Domain::IPV6] {
            let s = socket(domain, Type::STREAM);
            for name in [libc::IP_MULTICAST_TTL, libc::IP_MULTICAST_IF] {
                assert_eq!(set(&s, libc::IPPROTO_IP, name, 3), Err(libc::EINVAL), "{domain:?} {name}");
            }
            assert_eq!(get(&s, libc::IPPROTO_IP, libc::IP_MULTICAST_TTL), Ok(1));
            assert_eq!(set(&s, libc::IPPROTO_IP, libc::IP_MULTICAST_LOOP, 0), Ok(()));
        }
        let s = socket(Domain::IPV6, Type::STREAM);
        for name in [libc::IPV6_MULTICAST_HOPS, libc::IPV6_MULTICAST_IF] {
            assert_eq!(set(&s, libc::IPPROTO_IPV6, name, 3), Err(libc::ENOPROTOOPT), "{name}");
        }
        assert_eq!(get(&s, libc::IPPROTO_IPV6, libc::IPV6_MULTICAST_HOPS), Ok(1));
        assert_eq!(set(&s, libc::IPPROTO_IPV6, libc::IPV6_MULTICAST_LOOP, 0), Ok(()));
    }

    /// Pins: a TCP socket keeps its IP_TOS and IPV6_TCLASS without the two ECN bits, which a UDP socket keeps.
    async fn tcp_keeps_no_ecn_bits_in_its_tos() {
        let tcp4 = socket(Domain::IPV4, Type::STREAM);
        set(&tcp4, libc::IPPROTO_IP, libc::IP_TOS, 0x13).unwrap();
        assert_eq!(get(&tcp4, libc::IPPROTO_IP, libc::IP_TOS), Ok(0x10));
        let tcp6 = socket(Domain::IPV6, Type::STREAM);
        set(&tcp6, libc::IPPROTO_IP, libc::IP_TOS, 0x13).unwrap();
        assert_eq!(get(&tcp6, libc::IPPROTO_IP, libc::IP_TOS), Ok(0x10));
        set(&tcp6, libc::IPPROTO_IPV6, libc::IPV6_TCLASS, 0x2b).unwrap();
        assert_eq!(get(&tcp6, libc::IPPROTO_IPV6, libc::IPV6_TCLASS), Ok(0x28));
        let udp = socket(Domain::IPV4, Type::DGRAM);
        set(&udp, libc::IPPROTO_IP, libc::IP_TOS, 0x13).unwrap();
        assert_eq!(get(&udp, libc::IPPROTO_IP, libc::IP_TOS), Ok(0x13));
    }

    /// Pins: IP_PKTINFO, IP_RECVTOS, IPV6_RECVPKTINFO, IPV6_RECVTCLASS, IPV6_MULTICAST_IF and UDP_CORK read 0 before they are set.
    async fn more_options_read_their_defaults() {
        let zero = [
            (Domain::IPV4, Type::DGRAM, libc::IPPROTO_IP, libc::IP_PKTINFO),
            (Domain::IPV4, Type::STREAM, libc::IPPROTO_IP, libc::IP_PKTINFO),
            (Domain::IPV4, Type::DGRAM, libc::IPPROTO_IP, libc::IP_RECVTOS),
            (Domain::IPV4, Type::DGRAM, libc::SOL_UDP, libc::UDP_CORK),
            (Domain::IPV6, Type::DGRAM, libc::IPPROTO_IPV6, libc::IPV6_RECVPKTINFO),
            (Domain::IPV6, Type::DGRAM, libc::IPPROTO_IPV6, libc::IPV6_RECVTCLASS),
            (Domain::IPV6, Type::DGRAM, libc::IPPROTO_IPV6, libc::IPV6_MULTICAST_IF),
            (Domain::IPV6, Type::STREAM, libc::IPPROTO_IPV6, libc::IPV6_RECVPKTINFO),
        ];
        for (domain, ty, level, name) in zero {
            let s = socket(domain, ty);
            assert_eq!(get(&s, level, name), Ok(0), "{domain:?} {ty:?} {level} {name}");
        }
    }

    /// Pins: an option that can only be read cannot be set: SO_ACCEPTCONN, SO_TYPE, SO_DOMAIN, SO_PROTOCOL, SO_ERROR, SO_PEERCRED and TCP's TCP_INFO fail with ENOPROTOOPT, on TCP, UDP and Unix sockets. SO_REUSEPORT turned on fails with EOPNOTSUPP on a Unix socket, stream or datagram, and stays off; turning it off succeeds.
    async fn options_linux_refuses_to_set() {
        for (domain, ty) in [(Domain::IPV4, Type::STREAM), (Domain::IPV4, Type::DGRAM), (Domain::UNIX, Type::STREAM)] {
            let s = socket(domain, ty);
            for name in [
                libc::SO_ACCEPTCONN,
                libc::SO_TYPE,
                libc::SO_DOMAIN,
                libc::SO_PROTOCOL,
                libc::SO_ERROR,
                libc::SO_PEERCRED,
            ] {
                assert_eq!(set(&s, libc::SOL_SOCKET, name, 1), Err(libc::ENOPROTOOPT), "{domain:?} {ty:?} {name}");
            }
        }
        let tcp = socket(Domain::IPV4, Type::STREAM);
        assert_eq!(set(&tcp, libc::IPPROTO_TCP, libc::TCP_INFO, 1), Err(libc::ENOPROTOOPT));
        for ty in [Type::STREAM, Type::DGRAM] {
            let u = socket(Domain::UNIX, ty);
            assert_eq!(set(&u, libc::SOL_SOCKET, libc::SO_REUSEPORT, 1), Err(libc::EOPNOTSUPP), "{ty:?}");
            assert_eq!(get(&u, libc::SOL_SOCKET, libc::SO_REUSEPORT), Ok(0), "{ty:?}");
            assert_eq!(set(&u, libc::SOL_SOCKET, libc::SO_REUSEPORT, 0), Ok(()), "{ty:?}");
        }
    }
}
