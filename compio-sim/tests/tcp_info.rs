//! `getsockopt(IPPROTO_TCP, TCP_INFO)` on simulated TCP sockets, filled from
//! the connection's simulated state, with `--cfg compio_sim`. The
//! conformance suite pins what the kernel and the simulation share.
#![cfg(all(compio_sim, target_os = "linux"))]

use std::os::fd::{AsRawFd, RawFd};
use std::time::Duration;

use compio::BufResult;
use compio::io::{AsyncReadExt, AsyncWriteExt};
use compio::net::{TcpListener, TcpStream};
use compio_sim::{Builder, machine, process};

// Byte offsets of fields of the kernel's `struct tcp_info`.
const RTT: usize = 68;
const RTTVAR: usize = 72;
const SND_CWND: usize = 80;
const TOTAL_RETRANS: usize = 100;
const BYTES_ACKED: usize = 120;
const MIN_RTT: usize = 148;
const DATA_SEGS_OUT: usize = 156;
const DELIVERY_RATE: usize = 160;
const BYTES_SENT: usize = 200;

fn tcp_info(fd: RawFd) -> Vec<u8> {
    let mut buf = vec![0u8; 512];
    let mut len = buf.len() as libc::socklen_t;
    // SAFETY: `buf` has `len` writable bytes and `len` is a valid length that
    // the call updates; both outlive the call.
    #[allow(unsafe_code)]
    let rc = unsafe {
        libc::getsockopt(
            fd,
            libc::IPPROTO_TCP,
            libc::TCP_INFO,
            buf.as_mut_ptr().cast(),
            &raw mut len,
        )
    };
    assert_eq!(rc, 0, "{}", std::io::Error::last_os_error());
    buf.truncate(len as usize);
    buf
}

fn u32_at(info: &[u8], at: usize) -> u32 {
    u32::from_ne_bytes(info[at..at + 4].try_into().unwrap())
}

fn u64_at(info: &[u8], at: usize) -> u64 {
    u64::from_ne_bytes(info[at..at + 8].try_into().unwrap())
}

/// Sends 1000 bytes from the root host to a server on another machine, waits
/// until the server has read them, and returns the client's `tcp_info`.
fn client_info(builder: &mut Builder) -> Vec<u8> {
    let mut sim = builder.build().unwrap();
    sim.block_on(async {
        let dc = machine::add_datacenter();
        let host = machine::add("server", dc);
        process::spawn_on(host, "server", || async {
            let listener = TcpListener::bind("0.0.0.0:80").await.unwrap();
            let (mut conn, _) = listener.accept().await.unwrap();
            let BufResult(res, _) = conn.read_exact(vec![0u8; 1000]).await;
            res.unwrap();
            std::future::pending::<()>().await;
        });
        compio::time::sleep(Duration::from_millis(1)).await;
        let mut client = TcpStream::connect("server:80").await.unwrap();
        for _ in 0..4 {
            client.write_all(vec![1u8; 250]).await.unwrap();
        }
        compio::time::sleep(Duration::from_secs(1)).await;
        tcp_info(client.as_raw_fd())
    })
    .unwrap()
}

#[test]
fn rtt_follows_the_path_latency() {
    let latency = Duration::from_millis(3);
    let info = client_info(Builder::new().net_latency(latency, latency));
    // There and back: twice the one-way latency, with no variation left
    // after the first sample's.
    assert_eq!(u32_at(&info, RTT), 6000);
    assert_eq!(u32_at(&info, MIN_RTT), 6000);
    assert!(u32_at(&info, RTTVAR) <= 3000, "{}", u32_at(&info, RTTVAR));
    assert_eq!(u64_at(&info, BYTES_SENT), 1000);
    assert_eq!(u64_at(&info, BYTES_ACKED), 1000);
    assert_eq!(u32_at(&info, DATA_SEGS_OUT), 4);
    assert_eq!(u32_at(&info, SND_CWND), 10);
    assert_eq!(u32_at(&info, TOTAL_RETRANS), 0);
    assert!(u64_at(&info, DELIVERY_RATE) > 0);
}

#[test]
fn tcp_info_replays_from_the_seed() {
    for seed in 0..16 {
        let first = client_info(Builder::new().seed(seed));
        let second = client_info(Builder::new().seed(seed));
        assert_eq!(first, second, "seed {seed}");
        // The default one-way latency is 50 µs to 2 ms.
        let rtt = u32_at(&first, RTT);
        assert!((100..=4000).contains(&rtt), "seed {seed}: rtt {rtt} µs");
    }
}
