//! Socket I/O through libc's `sendmsg`, `recvmsg`, `sendto`, `readv` and
//! `writev`, on sockets made with `std::net`: how the kernel reads a
//! `msghdr` and an iovec array, and the limits it puts on a datagram.

#![allow(unsafe_code, reason = "calls libc's socket functions directly")]

use std::io;
use std::mem::{size_of, zeroed};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, UdpSocket};
use std::os::fd::AsRawFd;

use compio_sim_conformance::conformance;
use socket2::SockAddr;

/// Two UDP sockets on the loopback address of `ip`'s family.
fn udp_pair(ip: IpAddr) -> (UdpSocket, UdpSocket) {
    let a = UdpSocket::bind((ip, 0)).unwrap();
    let b = UdpSocket::bind((ip, 0)).unwrap();
    (a, b)
}

fn v4() -> IpAddr {
    IpAddr::V4(Ipv4Addr::LOCALHOST)
}

fn v6() -> IpAddr {
    IpAddr::V6(Ipv6Addr::LOCALHOST)
}

/// The C result of a call that returns a count.
fn result(n: isize) -> io::Result<usize> {
    if n < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(n as usize)
    }
}

fn iovecs(bufs: &[&[u8]]) -> Vec<libc::iovec> {
    bufs.iter()
        .map(|b| libc::iovec {
            iov_base: b.as_ptr().cast_mut().cast(),
            iov_len: b.len(),
        })
        .collect()
}

/// `sendmsg` of `bufs` on `fd`, to the `name_len` bytes at `name`.
fn send_msg(fd: i32, bufs: &[&[u8]], name: Option<&[u8]>, name_len: u32) -> io::Result<usize> {
    let iov = iovecs(bufs);
    // SAFETY: a zeroed msghdr is a valid empty one.
    let mut msg: libc::msghdr = unsafe { zeroed() };
    msg.msg_iov = iov.as_ptr().cast_mut();
    msg.msg_iovlen = iov.len();
    if let Some(name) = name {
        assert!(
            name_len as usize <= name.len(),
            "the name buffer covers its length"
        );
        msg.msg_name = name.as_ptr().cast_mut().cast();
        msg.msg_namelen = name_len;
    }
    // SAFETY: the iovecs and the name point at live buffers of their lengths.
    result(unsafe { libc::sendmsg(fd, &msg, 0) })
}

/// What a `recvmsg` returned besides its count.
struct Received {
    len: usize,
    from: Option<SocketAddr>,
    name_len: u32,
    flags: i32,
    control: Vec<u8>,
}

/// `recvmsg` on `fd` into `bufs`, with a name buffer and `control` bytes of
/// room for control messages.
fn recv_msg(fd: i32, bufs: &mut [&mut [u8]], control: usize, flags: i32) -> io::Result<Received> {
    let mut iov: Vec<libc::iovec> = bufs
        .iter_mut()
        .map(|b| libc::iovec {
            iov_base: b.as_mut_ptr().cast(),
            iov_len: b.len(),
        })
        .collect();
    // SAFETY: a zeroed sockaddr_storage and msghdr are valid.
    let mut name: libc::sockaddr_storage = unsafe { zeroed() };
    // SAFETY: as above.
    let mut msg: libc::msghdr = unsafe { zeroed() };
    let mut cbuf = vec![0u8; control];
    msg.msg_iov = iov.as_mut_ptr();
    msg.msg_iovlen = iov.len();
    msg.msg_name = (&raw mut name).cast();
    msg.msg_namelen = size_of::<libc::sockaddr_storage>() as u32;
    if control > 0 {
        msg.msg_control = cbuf.as_mut_ptr().cast();
        msg.msg_controllen = control;
    }
    // SAFETY: every pointer in `msg` names a live buffer of its length.
    let len = result(unsafe { libc::recvmsg(fd, &mut msg, flags) })?;
    cbuf.truncate(msg.msg_controllen);
    Ok(Received {
        len,
        from: socket_addr(&name, msg.msg_namelen),
        name_len: msg.msg_namelen,
        flags: msg.msg_flags,
        control: cbuf,
    })
}

/// The socket address in the first `len` bytes of `storage`, if any.
fn socket_addr(storage: &libc::sockaddr_storage, len: u32) -> Option<SocketAddr> {
    if len == 0 {
        return None;
    }
    // SAFETY: the storage holds `len` bytes of an address the kernel wrote.
    let addr = unsafe {
        let mut copy: socket2::SockAddrStorage = zeroed();
        std::ptr::copy_nonoverlapping(
            std::ptr::from_ref(storage).cast::<u8>(),
            (&raw mut copy).cast::<u8>(),
            len as usize,
        );
        SockAddr::new(copy, len)
    };
    addr.as_socket()
}

/// The bytes of `addr` as a C `sockaddr`.
fn raw_addr(addr: SocketAddr) -> Vec<u8> {
    let addr = SockAddr::from(addr);
    // SAFETY: a SockAddr holds `len()` bytes at `as_ptr()`.
    unsafe { std::slice::from_raw_parts(addr.as_ptr().cast::<u8>(), addr.len() as usize) }.to_vec()
}

/// The control messages in `control`: level, type and data.
fn control_messages(control: &[u8]) -> Vec<(i32, i32, Vec<u8>)> {
    let mut out = Vec::new();
    // SAFETY: a zeroed msghdr is valid; the CMSG macros only read within
    // `control`, whose length the msghdr gives.
    unsafe {
        let mut msg: libc::msghdr = zeroed();
        msg.msg_control = control.as_ptr().cast_mut().cast();
        msg.msg_controllen = control.len();
        let mut cmsg = libc::CMSG_FIRSTHDR(&msg);
        while !cmsg.is_null() {
            let header = *cmsg;
            let data_len = header.cmsg_len - libc::CMSG_LEN(0) as usize;
            let data = std::slice::from_raw_parts(libc::CMSG_DATA(cmsg), data_len).to_vec();
            out.push((header.cmsg_level, header.cmsg_type, data));
            cmsg = libc::CMSG_NXTHDR(&msg, cmsg);
        }
    }
    out
}

fn set_int_option(fd: i32, level: i32, name: i32, value: i32) -> io::Result<()> {
    // SAFETY: the value is a live int of the length given.
    let rc = unsafe {
        libc::setsockopt(
            fd,
            level,
            name,
            (&raw const value).cast(),
            size_of::<i32>() as u32,
        )
    };
    result(rc as isize).map(drop)
}

conformance! {
    /// Pins: sendmsg gathers its iovecs into one datagram, and recvmsg
    /// scatters it over its iovecs, names the sender (`msg_namelen` is a
    /// `sockaddr_in`'s size), and sets no flags and no control length when
    /// no option asks for control messages.
    async fn sendmsg_and_recvmsg_gather_and_scatter_a_datagram() {
        let (a, b) = udp_pair(v4());
        let to = raw_addr(b.local_addr().unwrap());
        let n = send_msg(a.as_raw_fd(), &[b"he", b"llo"], Some(&to), to.len() as u32).unwrap();
        assert_eq!(n, 5);
        let (mut first, mut second) = ([0u8; 3], [0u8; 8]);
        let got = recv_msg(b.as_raw_fd(), &mut [&mut first, &mut second], 64, 0).unwrap();
        assert_eq!(got.len, 5);
        assert_eq!((&first, &second[..2]), (b"hel", &b"lo"[..]));
        assert_eq!(got.from, Some(a.local_addr().unwrap()));
        assert_eq!(got.name_len as usize, size_of::<libc::sockaddr_in>());
        assert_eq!(got.flags, 0);
        assert!(got.control.is_empty(), "no control messages: {:?}", got.control);
    }

    /// Pins: recvmsg into a buffer smaller than the datagram returns the
    /// part that fits with MSG_TRUNC in `msg_flags`, and with the MSG_TRUNC
    /// flag returns the datagram's whole length.
    async fn recvmsg_flags_a_truncated_datagram() {
        let (a, b) = udp_pair(v4());
        let to = b.local_addr().unwrap();
        a.send_to(b"0123456789", to).unwrap();
        a.send_to(b"0123456789", to).unwrap();
        let mut buf = [0u8; 4];
        let got = recv_msg(b.as_raw_fd(), &mut [&mut buf], 0, 0).unwrap();
        assert_eq!((got.len, &buf), (4, b"0123"));
        assert_ne!(got.flags & libc::MSG_TRUNC, 0, "flags {:#x}", got.flags);
        let got = recv_msg(b.as_raw_fd(), &mut [&mut buf], 0, libc::MSG_TRUNC).unwrap();
        assert_eq!(got.len, 10);
        assert_ne!(got.flags & libc::MSG_TRUNC, 0, "flags {:#x}", got.flags);
    }

    /// Pins: with IP_PKTINFO and IP_RECVTOS on, recvmsg delivers an
    /// `in_pktinfo` (interface 1, the loopback address) and the sender's TOS
    /// byte.
    async fn recvmsg_delivers_ipv4_pktinfo_and_tos() {
        let (a, b) = udp_pair(v4());
        set_int_option(b.as_raw_fd(), libc::IPPROTO_IP, libc::IP_PKTINFO, 1).unwrap();
        set_int_option(b.as_raw_fd(), libc::IPPROTO_IP, libc::IP_RECVTOS, 1).unwrap();
        set_int_option(a.as_raw_fd(), libc::IPPROTO_IP, libc::IP_TOS, 0x10).unwrap();
        a.send_to(b"x", b.local_addr().unwrap()).unwrap();
        let mut buf = [0u8; 4];
        let got = recv_msg(b.as_raw_fd(), &mut [&mut buf], 128, 0).unwrap();
        assert_eq!(got.len, 1);
        let messages = control_messages(&got.control);
        let pktinfo = messages
            .iter()
            .find(|(l, t, _)| (*l, *t) == (libc::IPPROTO_IP, libc::IP_PKTINFO))
            .expect("an IP_PKTINFO message");
        assert_eq!(pktinfo.2.len(), size_of::<libc::in_pktinfo>());
        assert_eq!(i32::from_ne_bytes(pktinfo.2[..4].try_into().unwrap()), 1);
        assert_eq!(pktinfo.2[8..12], [127, 0, 0, 1]);
        let tos = messages
            .iter()
            .find(|(l, t, _)| (*l, *t) == (libc::IPPROTO_IP, libc::IP_TOS))
            .expect("an IP_TOS message");
        assert_eq!(tos.2, [0x10]);
    }

    /// Pins: with IPV6_RECVPKTINFO and IPV6_RECVTCLASS on, recvmsg delivers
    /// an `in6_pktinfo` (`::1`, interface 1) and the traffic class as an int.
    async fn recvmsg_delivers_ipv6_pktinfo_and_tclass() {
        let (a, b) = udp_pair(v6());
        set_int_option(b.as_raw_fd(), libc::IPPROTO_IPV6, libc::IPV6_RECVPKTINFO, 1).unwrap();
        set_int_option(b.as_raw_fd(), libc::IPPROTO_IPV6, libc::IPV6_RECVTCLASS, 1).unwrap();
        set_int_option(a.as_raw_fd(), libc::IPPROTO_IPV6, libc::IPV6_TCLASS, 0x20).unwrap();
        a.send_to(b"x", b.local_addr().unwrap()).unwrap();
        let mut buf = [0u8; 4];
        let got = recv_msg(b.as_raw_fd(), &mut [&mut buf], 128, 0).unwrap();
        assert_eq!(got.len, 1);
        assert_eq!(got.name_len as usize, size_of::<libc::sockaddr_in6>());
        let messages = control_messages(&got.control);
        let pktinfo = messages
            .iter()
            .find(|(l, t, _)| (*l, *t) == (libc::IPPROTO_IPV6, libc::IPV6_PKTINFO))
            .expect("an IPV6_PKTINFO message");
        assert_eq!(pktinfo.2.len(), size_of::<libc::in6_pktinfo>());
        assert_eq!(pktinfo.2[..16], Ipv6Addr::LOCALHOST.octets());
        assert_eq!(u32::from_ne_bytes(pktinfo.2[16..20].try_into().unwrap()), 1);
        let tclass = messages
            .iter()
            .find(|(l, t, _)| (*l, *t) == (libc::IPPROTO_IPV6, libc::IPV6_TCLASS))
            .expect("an IPV6_TCLASS message");
        assert_eq!(tclass.2, 0x20i32.to_ne_bytes());
    }

    /// Pins: writev gathers and readv scatters, on a connected UDP pair.
    async fn writev_and_readv_gather_and_scatter() {
        let (a, b) = udp_pair(v4());
        a.connect(b.local_addr().unwrap()).unwrap();
        b.connect(a.local_addr().unwrap()).unwrap();
        let iov = iovecs(&[b"ab", b"cd"]);
        // SAFETY: the iovecs point at live buffers.
        let n = result(unsafe { libc::writev(a.as_raw_fd(), iov.as_ptr(), 2) }).unwrap();
        assert_eq!(n, 4);
        let (mut first, mut second) = ([0u8; 3], [0u8; 8]);
        let iov = [
            libc::iovec { iov_base: first.as_mut_ptr().cast(), iov_len: 3 },
            libc::iovec { iov_base: second.as_mut_ptr().cast(), iov_len: 8 },
        ];
        // SAFETY: as above, writable.
        let n = result(unsafe { libc::readv(b.as_raw_fd(), iov.as_ptr(), 2) }).unwrap();
        assert_eq!(n, 4);
        assert_eq!((&first, second[0]), (b"abc", b'd'));
    }
}

conformance! {
    /// Pins: a UDP datagram carries at most 65507 bytes over IPv4 and 65527
    /// over IPv6; a larger one fails with EMSGSIZE and the largest arrives
    /// whole.
    async fn udp_datagrams_are_limited_to_an_ip_packet() {
        for (ip, max) in [(v4(), 65_507), (v6(), 65_527)] {
            let (a, b) = udp_pair(ip);
            let to = b.local_addr().unwrap();
            let data = vec![7u8; max + 1];
            let err = a.send_to(&data, to).unwrap_err();
            assert_eq!(err.raw_os_error(), Some(libc::EMSGSIZE), "{ip}: {err}");
            assert_eq!(a.send_to(&data[..max], to).unwrap(), max);
            let mut buf = vec![0u8; max + 100];
            assert_eq!(b.recv(&mut buf).unwrap(), max, "{ip}");
        }
    }

    /// Pins: a dual-stack IPv6 socket sending to an IPv4-mapped address is
    /// held to IPv4's limit of 65507 bytes.
    async fn a_mapped_destination_takes_the_ipv4_limit() {
        let b = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let a = UdpSocket::bind((Ipv6Addr::UNSPECIFIED, 0)).unwrap();
        let port = b.local_addr().unwrap().port();
        let to = SocketAddr::from((Ipv4Addr::LOCALHOST.to_ipv6_mapped(), port));
        let err = a.send_to(&vec![0u8; 65_508], to).unwrap_err();
        assert_eq!(err.raw_os_error(), Some(libc::EMSGSIZE));
        assert_eq!(a.send_to(&vec![0u8; 65_507], to).unwrap(), 65_507);
    }
}

/// `sendto` of `data` on `fd` to the first `len` bytes of `addr`.
fn send_to(fd: i32, data: &[u8], addr: &[u8], len: u32) -> io::Result<usize> {
    assert!(len as usize <= addr.len().max(1));
    // SAFETY: `data` and `addr` are live buffers of their lengths.
    result(unsafe {
        libc::sendto(
            fd,
            data.as_ptr().cast(),
            data.len(),
            0,
            addr.as_ptr().cast(),
            len,
        )
    })
}

conformance! {
    /// Pins: sendmsg with a name buffer but `msg_namelen` 0 names no
    /// destination, so a connected UDP socket sends to its peer.
    async fn sendmsg_with_a_zero_name_length_sends_to_the_peer() {
        let (a, b) = udp_pair(v4());
        a.connect(b.local_addr().unwrap()).unwrap();
        let name = [0u8; size_of::<libc::sockaddr_storage>()];
        assert_eq!(send_msg(a.as_raw_fd(), &[b"hi"], Some(&name), 0).unwrap(), 2);
        let mut buf = [0u8; 4];
        assert_eq!(b.recv(&mut buf).unwrap(), 2);
        assert_eq!(&buf[..2], b"hi");
    }

    /// Pins: sendmsg takes a `msg_namelen` longer than a `sockaddr_storage`,
    /// reading only a `sockaddr_storage`'s worth.
    async fn sendmsg_clamps_a_long_name_length() {
        let (a, b) = udp_pair(v4());
        let mut name = [0u8; 512];
        let to = raw_addr(b.local_addr().unwrap());
        name[..to.len()].copy_from_slice(&to);
        assert_eq!(send_msg(a.as_raw_fd(), &[b"hi"], Some(&name), 300).unwrap(), 2);
        let mut buf = [0u8; 4];
        assert_eq!(b.recv(&mut buf).unwrap(), 2);
    }

    /// Pins: sendto with an address of length 0 fails with EINVAL, even on a
    /// connected UDP socket.
    async fn sendto_an_empty_address_is_invalid() {
        let (a, b) = udp_pair(v4());
        a.connect(b.local_addr().unwrap()).unwrap();
        let name = [0u8; size_of::<libc::sockaddr_storage>()];
        let err = send_to(a.as_raw_fd(), b"hi", &name, 0).unwrap_err();
        assert_eq!(err.raw_os_error(), Some(libc::EINVAL));
    }
}

conformance! {
    /// Pins: readv and writev fail with EINVAL for a negative count or one
    /// past IOV_MAX (1024), without reading the array.
    async fn readv_and_writev_check_their_count() {
        let (a, b) = udp_pair(v4());
        a.connect(b.local_addr().unwrap()).unwrap();
        b.connect(a.local_addr().unwrap()).unwrap();
        let mut buf = [0u8; 8];
        let iov: Vec<libc::iovec> = (0..1025)
            .map(|_| libc::iovec { iov_base: buf.as_mut_ptr().cast(), iov_len: buf.len() })
            .collect();
        for count in [-1, 1025] {
            // SAFETY: the array holds 1025 iovecs of one live buffer.
            let err = result(unsafe { libc::writev(a.as_raw_fd(), iov.as_ptr(), count) }).unwrap_err();
            assert_eq!(err.raw_os_error(), Some(libc::EINVAL), "writev {count}");
            // SAFETY: as above.
            let err = result(unsafe { libc::readv(b.as_raw_fd(), iov.as_ptr(), count) }).unwrap_err();
            assert_eq!(err.raw_os_error(), Some(libc::EINVAL), "readv {count}");
        }
    }
}

conformance! {
    /// Pins: a connected Unix stream refuses a destination with EISCONN,
    /// while a connected TCP stream ignores one.
    async fn a_connected_stream_and_a_destination() {
        use std::os::linux::net::SocketAddrExt;
        use std::os::unix::net::{UnixListener, UnixStream};
        // An abstract name: nothing to clean up on the real or the simulated
        // disk. The test thread's name tells this backend's run from the
        // others, which run at once in this process.
        let thread = std::thread::current();
        let name = format!(
            "compio-sim-conformance-{}-{}",
            std::process::id(),
            thread.name().unwrap_or("destination")
        );
        let addr = std::os::unix::net::SocketAddr::from_abstract_name(name).unwrap();
        let listener = UnixListener::bind_addr(&addr).unwrap();
        let left = UnixStream::connect_addr(&addr).unwrap();
        let (_right, _) = listener.accept().unwrap();
        let to = SockAddr::unix("/nonexistent/socket").unwrap();
        // SAFETY: a SockAddr holds `len()` bytes at `as_ptr()`.
        let raw = unsafe { std::slice::from_raw_parts(to.as_ptr().cast::<u8>(), to.len() as usize) };
        let err = send_to(left.as_raw_fd(), b"x", raw, to.len()).unwrap_err();
        assert_eq!(err.raw_os_error(), Some(libc::EISCONN));

        let listener = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let client = std::net::TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let elsewhere = raw_addr(SocketAddr::from((Ipv4Addr::LOCALHOST, 9)));
        assert_eq!(send_to(client.as_raw_fd(), b"x", &elsewhere, elsewhere.len() as u32).unwrap(), 1);
    }
}

fn int_option(fd: i32, level: i32, name: i32) -> io::Result<i32> {
    let mut value = 0i32;
    let mut len = size_of::<i32>() as u32;
    // SAFETY: the value is a live int, and `len` its length.
    let rc = unsafe { libc::getsockopt(fd, level, name, (&raw mut value).cast(), &mut len) };
    result(rc as isize).map(|_| value)
}

conformance! {
    /// Pins: boolean options set to any non-zero int read back as 1.
    async fn boolean_options_read_back_as_one() {
        let socket = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let fd = socket.as_raw_fd();
        for (level, name) in [
            (libc::SOL_SOCKET, libc::SO_KEEPALIVE),
            (libc::SOL_SOCKET, libc::SO_REUSEADDR),
            (libc::SOL_SOCKET, libc::SO_REUSEPORT),
            (libc::IPPROTO_TCP, libc::TCP_NODELAY),
        ] {
            set_int_option(fd, level, name, 5).unwrap();
            assert_eq!(int_option(fd, level, name).unwrap(), 1, "{level}/{name}");
            set_int_option(fd, level, name, 0).unwrap();
            assert_eq!(int_option(fd, level, name).unwrap(), 0, "{level}/{name}");
        }
    }

    /// Pins: a socket-level or TCP option shorter than an int fails with
    /// EINVAL.
    async fn an_int_option_needs_an_int() {
        let socket = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let one = 1u8;
        for (level, name) in [
            (libc::SOL_SOCKET, libc::SO_KEEPALIVE),
            (libc::SOL_SOCKET, libc::SO_REUSEADDR),
            (libc::IPPROTO_TCP, libc::TCP_NODELAY),
        ] {
            // SAFETY: the value is a live byte, and the length 1.
            let rc = unsafe { libc::setsockopt(socket.as_raw_fd(), level, name, (&raw const one).cast(), 1) };
            let err = result(rc as isize).unwrap_err();
            assert_eq!(err.raw_os_error(), Some(libc::EINVAL), "{level}/{name}");
        }
    }

    /// Pins: IP_TTL takes 1 to 255, and -1 restores the default of 64.
    async fn ip_ttl_is_checked_and_minus_one_restores_the_default() {
        let socket = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let fd = socket.as_raw_fd();
        for bad in [0, 256, -2] {
            let err = set_int_option(fd, libc::IPPROTO_IP, libc::IP_TTL, bad).unwrap_err();
            assert_eq!(err.raw_os_error(), Some(libc::EINVAL), "ttl {bad}");
        }
        set_int_option(fd, libc::IPPROTO_IP, libc::IP_TTL, 9).unwrap();
        assert_eq!(int_option(fd, libc::IPPROTO_IP, libc::IP_TTL).unwrap(), 9);
        set_int_option(fd, libc::IPPROTO_IP, libc::IP_TTL, -1).unwrap();
        assert_eq!(int_option(fd, libc::IPPROTO_IP, libc::IP_TTL).unwrap(), 64);
    }

    /// Pins: SO_LINGER reads back with `l_onoff` as 0 or 1.
    async fn linger_reads_back_its_switch_as_one() {
        let socket = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let fd = socket.as_raw_fd();
        let set = libc::linger { l_onoff: 5, l_linger: 7 };
        let mut got = libc::linger { l_onoff: 0, l_linger: 0 };
        let mut len = size_of::<libc::linger>() as u32;
        // SAFETY: both lingers are live, of the lengths given.
        let (set_rc, get_rc) = unsafe {
            (
                libc::setsockopt(fd, libc::SOL_SOCKET, libc::SO_LINGER, (&raw const set).cast(), len),
                libc::getsockopt(fd, libc::SOL_SOCKET, libc::SO_LINGER, (&raw mut got).cast(), &mut len),
            )
        };
        assert_eq!((set_rc, get_rc), (0, 0));
        assert_eq!((got.l_onoff, got.l_linger), (1, 7));
    }
}

conformance! {
    /// Pins: libc accept writes as much of the peer's address as fits and reports its full length; accept4 refuses unknown flags with EINVAL and sets O_NONBLOCK and FD_CLOEXEC from SOCK_NONBLOCK and SOCK_CLOEXEC.
    async fn libc_accept_and_accept4() {
        let listener = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let addr = listener.local_addr().unwrap();
        let first = std::net::TcpStream::connect(addr).unwrap();
        let second = std::net::TcpStream::connect(addr).unwrap();
        let fd = listener.as_raw_fd();

        // SAFETY: a zeroed sockaddr_storage is valid.
        let mut name: libc::sockaddr_storage = unsafe { zeroed() };
        let mut len: libc::socklen_t = 4;
        // SAFETY: `name` has room for `len` bytes.
        let conn = unsafe { libc::accept(fd, (&raw mut name).cast(), &mut len) };
        assert!(conn >= 0, "accept: {}", io::Error::last_os_error());
        assert_eq!(len as usize, size_of::<libc::sockaddr_in>(), "the full length");
        assert_eq!(i32::from(name.ss_family), libc::AF_INET);

        // SAFETY: null address and length pointers ask for no address.
        let err = result(unsafe { libc::accept4(fd, std::ptr::null_mut(), std::ptr::null_mut(), 0x4000_0000) } as isize).unwrap_err();
        assert_eq!(err.raw_os_error(), Some(libc::EINVAL));

        let flags = libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC;
        // SAFETY: as above.
        let conn2 = unsafe { libc::accept4(fd, std::ptr::null_mut(), std::ptr::null_mut(), flags) };
        assert!(conn2 >= 0, "accept4: {}", io::Error::last_os_error());
        // SAFETY: F_GETFL and F_GETFD only read the new fd's flags.
        let (status, descriptor) = unsafe { (libc::fcntl(conn2, libc::F_GETFL), libc::fcntl(conn2, libc::F_GETFD)) };
        assert_ne!(status & libc::O_NONBLOCK, 0);
        assert_ne!(descriptor & libc::FD_CLOEXEC, 0);
        // SAFETY: both fds are ours to close.
        unsafe {
            libc::close(conn);
            libc::close(conn2);
        }
        drop((first, second));
    }
}
