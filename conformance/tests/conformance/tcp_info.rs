//! `getsockopt(IPPROTO_TCP, TCP_INFO)`: the `struct tcp_info` of a TCP
//! socket, and the errors of other sockets.

use std::net::Ipv4Addr;
use std::os::fd::{AsRawFd, RawFd};

use compio::BufResult;
use compio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use compio::net::{TcpListener, TcpStream, UdpSocket};
use compio_sim_conformance::conformance;
use socket2::{Domain, Socket, Type};

const ANY_LOCAL: (Ipv4Addr, u16) = (Ipv4Addr::LOCALHOST, 0);

// `tcpi_state` values, from the kernel's `enum tcp_state`.
const ESTABLISHED: u8 = 1;
const CLOSE: u8 = 7;
const CLOSE_WAIT: u8 = 8;
const LISTEN: u8 = 10;

// Byte offsets of fields of the kernel's `struct tcp_info`.
const BYTES_RECEIVED: usize = 128;
const SEGS_IN: usize = 140;
const DATA_SEGS_IN: usize = 152;
const DATA_SEGS_OUT: usize = 156;
const BYTES_SENT: usize = 200;

/// The `struct tcp_info` of `fd`, as many bytes as the kernel filled in, read
/// into a buffer of `len` bytes.
fn tcp_info(fd: RawFd, len: usize) -> std::io::Result<Vec<u8>> {
    let mut buf = vec![0u8; len];
    let mut optlen = len as libc::socklen_t;
    // SAFETY: `buf` has `optlen` writable bytes and `optlen` is a valid
    // length that the call updates; both outlive the call.
    #[allow(unsafe_code)]
    let rc = unsafe {
        libc::getsockopt(
            fd,
            libc::IPPROTO_TCP,
            libc::TCP_INFO,
            buf.as_mut_ptr().cast(),
            &raw mut optlen,
        )
    };
    if rc != 0 {
        return Err(std::io::Error::last_os_error());
    }
    buf.truncate(optlen as usize);
    Ok(buf)
}

fn u32_at(info: &[u8], offset: usize) -> u32 {
    u32::from_ne_bytes(info[offset..offset + 4].try_into().unwrap())
}

fn u64_at(info: &[u8], offset: usize) -> u64 {
    u64::from_ne_bytes(info[offset..offset + 8].try_into().unwrap())
}

conformance! {
    /// Pins: a connected TCP socket reports ESTABLISHED, and counts the bytes
    /// and data segments it sent and received.
    async fn a_connection_counts_its_bytes() {
        let listener = TcpListener::bind(ANY_LOCAL).await.unwrap();
        let mut client = TcpStream::connect(listener.local_addr().unwrap()).await.unwrap();
        let (mut server, _) = listener.accept().await.unwrap();
        client.write_all(vec![7u8; 1000]).await.unwrap();
        let BufResult(res, _) = server.read_exact(vec![0u8; 1000]).await;
        res.unwrap();

        let sent = tcp_info(client.as_raw_fd(), 512).unwrap();
        assert!(sent.len() > BYTES_SENT + 8, "{} bytes", sent.len());
        assert_eq!(sent[0], ESTABLISHED);
        assert_eq!(u64_at(&sent, BYTES_SENT), 1000);
        assert!(u32_at(&sent, DATA_SEGS_OUT) >= 1);

        let received = tcp_info(server.as_raw_fd(), 512).unwrap();
        assert_eq!(received[0], ESTABLISHED);
        assert_eq!(u64_at(&received, BYTES_RECEIVED), 1000);
        assert!(u32_at(&received, DATA_SEGS_IN) >= 1);
        assert!(u32_at(&received, SEGS_IN) >= u32_at(&received, DATA_SEGS_IN));
    }

    /// Pins: a short buffer gets the start of the struct, and the length
    /// says how much.
    async fn a_short_buffer_gets_the_start() {
        let listener = TcpListener::bind(ANY_LOCAL).await.unwrap();
        let client = TcpStream::connect(listener.local_addr().unwrap()).await.unwrap();
        let _server = listener.accept().await.unwrap();
        let info = tcp_info(client.as_raw_fd(), 8).unwrap();
        assert_eq!(info.len(), 8);
        assert_eq!(info[0], ESTABLISHED);
    }

    /// Pins: the side that reads the peer's FIN is in CLOSE_WAIT.
    async fn reading_eof_leaves_close_wait() {
        let listener = TcpListener::bind(ANY_LOCAL).await.unwrap();
        let client = TcpStream::connect(listener.local_addr().unwrap()).await.unwrap();
        let (mut server, _) = listener.accept().await.unwrap();
        drop(client);
        let BufResult(n, _) = server.read(vec![0u8; 16]).await;
        assert_eq!(n.unwrap(), 0);
        assert_eq!(tcp_info(server.as_raw_fd(), 512).unwrap()[0], CLOSE_WAIT);
    }

    /// Pins: a listener reports LISTEN, and a socket that never connected
    /// CLOSE; neither fails.
    async fn listeners_and_idle_sockets_report_their_state() {
        let listener = TcpListener::bind(ANY_LOCAL).await.unwrap();
        assert_eq!(tcp_info(listener.as_raw_fd(), 512).unwrap()[0], LISTEN);
        let idle = Socket::new(Domain::IPV4, Type::STREAM, None).unwrap();
        let info = tcp_info(idle.as_raw_fd(), 512).unwrap();
        assert_eq!(info[0], CLOSE);
        assert_eq!(u64_at(&info, BYTES_RECEIVED), 0);
    }

    /// Pins: a UDP socket and a Unix socket both fail with EOPNOTSUPP.
    async fn other_sockets_have_no_tcp_info() {
        let udp = UdpSocket::bind(ANY_LOCAL).await.unwrap();
        let err = tcp_info(udp.as_raw_fd(), 512).unwrap_err();
        assert_eq!(err.raw_os_error(), Some(libc::EOPNOTSUPP));
        let unix = Socket::new(Domain::UNIX, Type::STREAM, None).unwrap();
        let err = tcp_info(unix.as_raw_fd(), 512).unwrap_err();
        assert_eq!(err.raw_os_error(), Some(libc::EOPNOTSUPP));
    }
}
