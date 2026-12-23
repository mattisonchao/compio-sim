//! The values `setsockopt` takes, refuses or adjusts, read back with
//! `getsockopt`.
#![allow(unsafe_code)]

use std::os::fd::AsRawFd;

use compio_sim_conformance::conformance;
use socket2::{Domain, Socket, Type};

/// `setsockopt` with the raw bytes of `value`: its errno on failure.
fn set(s: &Socket, level: i32, name: i32, value: &[u8]) -> Option<i32> {
    // SAFETY: the pointer and length are those of `value`.
    let r = unsafe {
        libc::setsockopt(
            s.as_raw_fd(),
            level,
            name,
            value.as_ptr().cast(),
            value.len() as libc::socklen_t,
        )
    };
    (r != 0).then(|| std::io::Error::last_os_error().raw_os_error().unwrap_or(0))
}

/// `getsockopt` into `cap` bytes: the bytes it gave, or its errno.
fn get(s: &Socket, level: i32, name: i32, cap: usize) -> Result<Vec<u8>, i32> {
    let mut buf = vec![0u8; cap];
    let mut len = cap as libc::socklen_t;
    // SAFETY: the pointer and length are those of `buf`.
    let r = unsafe {
        libc::getsockopt(
            s.as_raw_fd(),
            level,
            name,
            buf.as_mut_ptr().cast(),
            &mut len,
        )
    };
    if r != 0 {
        return Err(std::io::Error::last_os_error().raw_os_error().unwrap_or(0));
    }
    buf.truncate(len as usize);
    Ok(buf)
}

fn timeval(sec: i64, usec: i64) -> Vec<u8> {
    [sec.to_ne_bytes(), usec.to_ne_bytes()].concat()
}

conformance! {
    /// Pins: SO_RCVTIMEO and SO_SNDTIMEO take a whole struct timeval (EINVAL
    /// for less), microseconds in 0..1_000_000 (EDOM otherwise, keeping the
    /// old value), and a negative time as no timeout; a whole number of
    /// seconds reads back as set.
    async fn socket_timeouts_take_a_valid_timeval() {
        for name in [libc::SO_RCVTIMEO, libc::SO_SNDTIMEO] {
            let s = Socket::new(Domain::IPV4, Type::STREAM, None).unwrap();
            let read = |s: &Socket| get(s, libc::SOL_SOCKET, name, 16).unwrap();
            assert_eq!(read(&s), timeval(0, 0));
            assert_eq!(set(&s, libc::SOL_SOCKET, name, &timeval(3, 0)), None);
            assert_eq!(read(&s), timeval(3, 0));
            assert_eq!(set(&s, libc::SOL_SOCKET, name, &1i32.to_ne_bytes()), Some(libc::EINVAL));
            assert_eq!(set(&s, libc::SOL_SOCKET, name, &timeval(0, 1_000_000)), Some(libc::EDOM));
            assert_eq!(set(&s, libc::SOL_SOCKET, name, &timeval(0, -1)), Some(libc::EDOM));
            assert_eq!(read(&s), timeval(3, 0));
            assert_eq!(set(&s, libc::SOL_SOCKET, name, &timeval(-1, 500)), None);
            assert_eq!(read(&s), timeval(0, 0));
            // A short buffer takes the start of the value.
            assert_eq!(set(&s, libc::SOL_SOCKET, name, &timeval(5, 0)), None);
            assert_eq!(get(&s, libc::SOL_SOCKET, name, 8).unwrap(), 5i64.to_ne_bytes());
        }
    }

    /// Pins: values Linux refuses, keeping the old one: a negative
    /// TCP_USER_TIMEOUT (EINVAL), an SO_PRIORITY outside 0 to 6 for a
    /// process without CAP_NET_ADMIN (EPERM). A device name SO_BINDTODEVICE
    /// holds is read only into room for the longest (IFNAMSIZ, EINVAL for
    /// less); none reads as empty into any room.
    async fn options_refuse_values_out_of_range() {
        let int = |v: i32| v.to_ne_bytes();
        let s = Socket::new(Domain::IPV4, Type::STREAM, None).unwrap();
        let tcp = libc::IPPROTO_TCP;
        assert_eq!(set(&s, tcp, libc::TCP_USER_TIMEOUT, &int(500)), None);
        assert_eq!(set(&s, tcp, libc::TCP_USER_TIMEOUT, &int(-1)), Some(libc::EINVAL));
        assert_eq!(get(&s, tcp, libc::TCP_USER_TIMEOUT, 4).unwrap(), int(500));
        let sol = libc::SOL_SOCKET;
        assert_eq!(set(&s, sol, libc::SO_PRIORITY, &int(6)), None);
        assert_eq!(set(&s, sol, libc::SO_PRIORITY, &int(7)), Some(libc::EPERM));
        assert_eq!(set(&s, sol, libc::SO_PRIORITY, &int(-1)), Some(libc::EPERM));
        assert_eq!(get(&s, sol, libc::SO_PRIORITY, 4).unwrap(), int(6));
        assert_eq!(get(&s, sol, libc::SO_BINDTODEVICE, 16).unwrap(), b"");
        assert_eq!(get(&s, sol, libc::SO_BINDTODEVICE, 15).unwrap(), b"");
        assert_eq!(set(&s, sol, libc::SO_BINDTODEVICE, b"lo\0"), None);
        assert_eq!(get(&s, sol, libc::SO_BINDTODEVICE, 16).unwrap(), b"lo\0");
        assert_eq!(get(&s, sol, libc::SO_BINDTODEVICE, 15), Err(libc::EINVAL));
    }

    /// Pins: SO_PEERCRED of a Unix stream socket that listens or is
    /// connected names the process that made its peer (here this one: its
    /// pid, uid and gid), and still does after the peer closes; any other
    /// socket (TCP, an unconnected Unix stream, a Unix datagram) names
    /// nobody: pid 0, ids -1. A short buffer takes the start of it.
    async fn so_peercred_names_a_unix_streams_peer() {
        let dir = compio_sim_conformance::Scratch::new();
        let path = dir.join("s");
        let ucred = |s: &Socket| get(s, libc::SOL_SOCKET, libc::SO_PEERCRED, 12).unwrap();
        // SAFETY: these calls take nothing and only read the process's ids.
        let mine = unsafe { [libc::getpid().cast_unsigned(), libc::getuid(), libc::getgid()] };
        let mine: Vec<u8> = mine.iter().flat_map(|v| v.to_ne_bytes()).collect();
        let nobody: Vec<u8> = [0u32, u32::MAX, u32::MAX].iter().flat_map(|v| v.to_ne_bytes()).collect();

        let listener = Socket::new(Domain::UNIX, Type::STREAM, None).unwrap();
        listener.bind(&socket2::SockAddr::unix(&path).unwrap()).unwrap();
        listener.listen(4).unwrap();
        listener.set_nonblocking(true).unwrap();
        let client = Socket::new(Domain::UNIX, Type::STREAM, None).unwrap();
        client.set_nonblocking(true).unwrap();
        client.connect(&socket2::SockAddr::unix(&path).unwrap()).unwrap();
        compio::time::sleep(std::time::Duration::from_millis(10)).await;
        let (server, _) = listener.accept().unwrap();
        for s in [&listener, &client, &server] {
            assert_eq!(ucred(s), mine);
        }
        assert_eq!(get(&client, libc::SOL_SOCKET, libc::SO_PEERCRED, 8).unwrap(), mine[..8]);
        drop(server);
        assert_eq!(ucred(&client), mine);

        let tcp = Socket::new(Domain::IPV4, Type::STREAM, None).unwrap();
        let unconnected = Socket::new(Domain::UNIX, Type::STREAM, None).unwrap();
        let datagram = Socket::new(Domain::UNIX, Type::DGRAM, None).unwrap();
        for s in [&tcp, &unconnected, &datagram] {
            assert_eq!(ucred(s), nobody);
        }
    }
}
