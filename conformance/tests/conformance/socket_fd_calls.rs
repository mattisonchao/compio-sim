//! The fd calls of libc on a socket, beyond sending and receiving: its
//! status flags and fd flags, the calls a socket has no use for (`pread`,
//! `pwrite`, `posix_fadvise`), `flock`, and empty reads and writes. And a
//! file's status flags, as opened and as `F_SETFL` changes them.

use std::net::{Ipv4Addr, SocketAddr};
use std::os::fd::AsRawFd;

use compio_sim_conformance::conformance;
use socket2::{Domain, SockAddr, Socket, Type};

fn errno() -> Option<i32> {
    std::io::Error::last_os_error().raw_os_error()
}

/// A connected TCP pair, client first.
fn pair() -> (Socket, Socket) {
    let l = Socket::new(Domain::IPV4, Type::STREAM, None).unwrap();
    l.bind(&SockAddr::from(SocketAddr::from((Ipv4Addr::LOCALHOST, 0))))
        .unwrap();
    l.listen(4).unwrap();
    let c = Socket::new(Domain::IPV4, Type::STREAM, None).unwrap();
    c.connect(&l.local_addr().unwrap()).unwrap();
    let (s, _) = l.accept().unwrap();
    (c, s)
}

conformance! {
    /// Pins: a socket's status flags read as O_RDWR, with O_NONBLOCK as F_SETFL or ioctl(FIONBIO) last set it, and its fd flags hold FD_CLOEXEC as SOCK_CLOEXEC or F_SETFD set it.
    async fn a_socket_reports_its_flags() {
        let s = Socket::new(Domain::IPV4, Type::STREAM, None).unwrap();
        let fd = s.as_raw_fd();
        // SAFETY: plain fcntl and ioctl calls on an open fd.
        #[allow(unsafe_code)]
        unsafe {
            let fl = libc::fcntl(fd, libc::F_GETFL);
            assert_eq!(fl & libc::O_ACCMODE, libc::O_RDWR, "flags {fl:#o}");
            assert_eq!(fl & libc::O_NONBLOCK, 0);
            assert_eq!(libc::fcntl(fd, libc::F_SETFL, fl | libc::O_NONBLOCK), 0);
            assert_ne!(libc::fcntl(fd, libc::F_GETFL) & libc::O_NONBLOCK, 0);
            let mut off: libc::c_int = 0;
            assert_eq!(libc::ioctl(fd, libc::FIONBIO, &mut off), 0);
            assert_eq!(libc::fcntl(fd, libc::F_GETFL) & libc::O_NONBLOCK, 0);
            assert_eq!(libc::fcntl(fd, libc::F_GETFL) & libc::O_ACCMODE, libc::O_RDWR);
            // socket2 opens its sockets close-on-exec.
            assert_eq!(libc::fcntl(fd, libc::F_GETFD), libc::FD_CLOEXEC);
            assert_eq!(libc::fcntl(fd, libc::F_SETFD, 0), 0);
            assert_eq!(libc::fcntl(fd, libc::F_GETFD), 0);
        }
    }

    /// Pins: calls a socket has no use for fail as on Linux: pread and pwrite with ESPIPE; posix_fadvise and flock succeed; an empty write gives 0, and so does an empty read that may wait.
    async fn a_socket_answers_file_calls() {
        let (c, s) = pair();
        let fd = c.as_raw_fd();
        let mut buf = [0u8; 4];
        // SAFETY: plain calls on an open fd with a valid buffer.
        #[allow(unsafe_code)]
        unsafe {
            assert_eq!(libc::pread(fd, buf.as_mut_ptr().cast(), 4, 0), -1);
            assert_eq!(errno(), Some(libc::ESPIPE));
            assert_eq!(libc::pwrite(fd, buf.as_ptr().cast(), 4, 0), -1);
            assert_eq!(errno(), Some(libc::ESPIPE));
            assert_eq!(libc::posix_fadvise(fd, 0, 0, libc::POSIX_FADV_SEQUENTIAL), 0);
            assert_eq!(libc::flock(fd, libc::LOCK_EX), 0);
            assert_eq!(libc::flock(fd, libc::LOCK_UN), 0);
            assert_eq!(libc::write(fd, buf.as_ptr().cast(), 0), 0);
            // A TCP read of nothing that may wait has all it asked for; one that
            // may not still finds nothing.
            assert_eq!(libc::read(s.as_raw_fd(), buf.as_mut_ptr().cast(), 0), 0);
            let r = libc::recv(s.as_raw_fd(), buf.as_mut_ptr().cast(), 0, libc::MSG_DONTWAIT);
            assert_eq!(r, -1);
            assert_eq!(errno(), Some(libc::EAGAIN));
        }
    }

    /// Pins: a file's status flags keep, from the open, its access mode, O_APPEND, O_NONBLOCK, O_DIRECT, O_NOATIME, O_NOFOLLOW, O_DSYNC and O_DIRECTORY, but not O_TRUNC (or O_CREAT).
    async fn a_file_reports_how_it_was_opened() {
        let dir = compio_sim_conformance::Scratch::new();
        compio::fs::write(dir.join("f"), b"x".to_vec()).await.0.unwrap();
        let kept = libc::O_ACCMODE
            | libc::O_APPEND
            | libc::O_NONBLOCK
            | libc::O_DIRECT
            | libc::O_NOATIME
            | libc::O_NOFOLLOW
            | libc::O_DSYNC
            | libc::O_DIRECTORY
            | libc::O_TRUNC
            | libc::O_CREAT;
        let cases = [
            (true, false, 0, libc::O_RDONLY),
            (false, true, 0, libc::O_WRONLY),
            (true, true, 0, libc::O_RDWR),
            (false, true, libc::O_APPEND, libc::O_WRONLY | libc::O_APPEND),
            (
                true,
                true,
                libc::O_DIRECT | libc::O_NONBLOCK,
                libc::O_RDWR | libc::O_DIRECT | libc::O_NONBLOCK,
            ),
            (true, false, libc::O_NOATIME | libc::O_NOFOLLOW, libc::O_NOATIME | libc::O_NOFOLLOW),
            (true, true, libc::O_DSYNC | libc::O_TRUNC, libc::O_RDWR | libc::O_DSYNC),
        ];
        for (read, write, flags, expected) in cases {
            let file = compio::fs::OpenOptions::new()
                .read(read)
                .write(write)
                .custom_flags(flags)
                .open(dir.join("f"))
                .await
                .unwrap();
            // SAFETY: a plain fcntl call on an open fd.
            #[allow(unsafe_code)]
            let fl = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GETFL) };
            assert_eq!(fl & kept, expected, "flags {flags:#o}: {fl:#o}");
        }
        let d = compio::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY)
            .open(dir.path())
            .await
            .unwrap();
        // SAFETY: as above.
        #[allow(unsafe_code)]
        let fl = unsafe { libc::fcntl(d.as_raw_fd(), libc::F_GETFL) };
        assert_eq!(fl & kept, libc::O_DIRECTORY);
    }

    /// Pins: F_SETFL changes a file's O_APPEND, O_NONBLOCK, O_DIRECT and O_NOATIME, not O_SYNC; a dup'ed fd shares them, as one open file; and O_APPEND set or cleared that way decides where positional writes land.
    async fn f_setfl_changes_an_open_file() {
        use compio::io::AsyncWriteAtExt;
        let dir = compio_sim_conformance::Scratch::new();
        let path = dir.join("f");
        compio::fs::write(&path, b"abcd".to_vec()).await.0.unwrap();
        let mut file = compio::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .await
            .unwrap();
        let fd = file.as_raw_fd();
        let settable = libc::O_APPEND | libc::O_NONBLOCK | libc::O_DIRECT | libc::O_NOATIME;
        // SAFETY: plain fcntl and dup calls on an open fd; the dup is closed.
        #[allow(unsafe_code)]
        let (via_dup, after) = unsafe {
            let dup = libc::dup(fd);
            let fl = libc::fcntl(dup, libc::F_GETFL);
            assert_eq!(libc::fcntl(dup, libc::F_SETFL, fl | settable | libc::O_SYNC), 0);
            let via_dup = libc::fcntl(dup, libc::F_GETFL);
            libc::close(dup);
            (via_dup, libc::fcntl(fd, libc::F_GETFL))
        };
        assert_eq!(via_dup & (settable | libc::O_SYNC), settable, "{via_dup:#o}");
        assert_eq!(after, via_dup, "one open file");
        // (O_DIRECT goes first: an unaligned direct write is invalid.)
        // SAFETY: as above.
        #[allow(unsafe_code)]
        unsafe {
            assert_eq!(libc::fcntl(fd, libc::F_SETFL, after & !libc::O_DIRECT), 0);
        }
        // With O_APPEND set after the open, a write at 0 appends.
        file.write_all_at(b"Z".to_vec(), 0).await.0.unwrap();
        assert_eq!(compio::fs::read(&path).await.unwrap(), b"abcdZ");
        // SAFETY: as above.
        #[allow(unsafe_code)]
        unsafe {
            let flags = after & !libc::O_APPEND & !libc::O_DIRECT;
            assert_eq!(libc::fcntl(fd, libc::F_SETFL, flags), 0);
        }
        file.write_all_at(b"Q".to_vec(), 0).await.0.unwrap();
        assert_eq!(compio::fs::read(&path).await.unwrap(), b"QbcdZ");
    }
}
