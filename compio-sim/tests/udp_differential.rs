//! The simulated network's UDP against the real one: random sequences of
//! datagram calls (bind, connect, disconnect, send and sendto of several
//! sizes, receives with several buffer sizes and flags, pending errors,
//! shutdown, close) run on loopback outside any simulation and inside one,
//! through libc in both, and every result must match: errno, the datagram's
//! length, truncation, sender and bytes. Ports differ between the two, so
//! each is named by the order it first appeared. With `--cfg compio_sim`
//! on Linux.
#![cfg(all(compio_sim, target_os = "linux"))]

use std::collections::BTreeMap;
use std::future::Future;
use std::mem::MaybeUninit;
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};
use std::time::Duration;

use compio_sim::Builder;
use socket2::{Domain, MaybeUninitSlice, SockAddr, Socket, Type};

const SLOTS: usize = 4;
/// Datagram sizes: empty, small, and the largest an IPv4 packet carries.
const LENS: [usize; 5] = [0, 1, 7, 64, 65_507];
/// Receive buffer sizes, from none to more than any datagram.
const BUFS: [usize; 5] = [0, 1, 8, 100, 70_000];

#[derive(Clone, Copy, Debug)]
enum Fam {
    V4,
    V6,
}

#[derive(Clone, Debug)]
enum Op {
    New(usize),
    BindAny(usize),
    Connect(usize, usize),
    ConnectClosed(usize, usize),
    Disconnect(usize),
    Send(usize, usize),
    SendTo(usize, usize, usize),
    SendToClosed(usize, usize, usize),
    Recv(usize, usize, bool, bool),
    SoError(usize),
    Shutdown(usize, u8),
    Close(usize),
    Name(usize),
    Peer(usize),
}

struct Lcg(u64);

impl Lcg {
    fn below(&mut self, n: usize) -> usize {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        ((self.0 >> 33) % n as u64) as usize
    }
}

fn ops(rng: &mut Lcg, n: usize) -> (Fam, Vec<Op>) {
    let fam = if rng.below(2) == 0 { Fam::V4 } else { Fam::V6 };
    let mut v = Vec::new();
    for _ in 0..n {
        let s = rng.below(SLOTS);
        let t = rng.below(SLOTS);
        v.push(match rng.below(16) {
            0 | 1 => Op::New(s),
            2 => Op::BindAny(s),
            3 => Op::Connect(s, t),
            4 => Op::ConnectClosed(s, t),
            5 => Op::Disconnect(s),
            6 => Op::Send(s, rng.below(LENS.len())),
            7 | 8 => Op::SendTo(s, t, rng.below(LENS.len())),
            9 => Op::SendToClosed(s, t, rng.below(LENS.len())),
            10..=12 => Op::Recv(
                s,
                rng.below(BUFS.len()),
                rng.below(4) == 0,
                rng.below(4) == 0,
            ),
            13 => Op::SoError(s),
            14 => match rng.below(3) {
                0 => Op::Shutdown(s, rng.below(3) as u8),
                1 => Op::Close(s),
                _ => Op::Peer(s),
            },
            _ => Op::Name(s),
        });
    }
    (fam, v)
}

/// Ports named by the order they first appeared.
#[derive(Default)]
struct Ports(BTreeMap<u16, usize>);

impl Ports {
    fn name(&mut self, addr: &SocketAddr) -> String {
        let next = self.0.len();
        let port = if addr.port() == 0 {
            "0".to_owned()
        } else {
            format!("p{}", self.0.entry(addr.port()).or_insert(next))
        };
        format!("{}:{port}", addr.ip())
    }
}

fn errno(e: &std::io::Error) -> String {
    format!("errno {:?}", e.raw_os_error())
}

fn outcome(r: std::io::Result<()>) -> String {
    match r {
        Ok(()) => "ok".into(),
        Err(e) => errno(&e),
    }
}

/// The bytes of a datagram sent by op `i`: they tell datagrams apart.
fn payload(i: usize, len: usize) -> Vec<u8> {
    (0..len).map(|k| (i * 31 + k) as u8).collect()
}

/// Runs `ops` on whatever network the calls reach: the kernel outside a
/// simulation, the simulated one inside. `settle` lets what is on its way
/// arrive between calls, as it has on a real loopback.
async fn run(fam: Fam, ops: &[Op], settle: bool) -> Vec<String> {
    let mut slots: Vec<Option<Socket>> = (0..SLOTS).map(|_| None).collect();
    // The last address of each slot's closed socket.
    let mut closed: Vec<Option<SockAddr>> = (0..SLOTS).map(|_| None).collect();
    let mut ports = Ports::default();
    let (domain, loopback) = match fam {
        Fam::V4 => (Domain::IPV4, SocketAddr::from((Ipv4Addr::LOCALHOST, 0))),
        Fam::V6 => (Domain::IPV6, SocketAddr::from((Ipv6Addr::LOCALHOST, 0))),
    };
    let local = |slots: &[Option<Socket>], t: usize| -> Option<SockAddr> {
        let addr = slots[t].as_ref()?.local_addr().ok()?;
        (addr.as_socket()?.port() != 0).then_some(addr)
    };
    let mut out = Vec::new();
    for (i, op) in ops.iter().enumerate() {
        let o = match *op {
            Op::New(s) => {
                if let Some(old) = slots[s].take() {
                    closed[s] = old.local_addr().ok();
                }
                match Socket::new(domain, Type::DGRAM, None) {
                    Ok(sock) => {
                        slots[s] = Some(sock);
                        "ok".into()
                    }
                    Err(e) => errno(&e),
                }
            }
            Op::Close(s) => match slots[s].take() {
                Some(old) => {
                    closed[s] = old.local_addr().ok();
                    "closed".into()
                }
                None => "no socket".into(),
            },
            _ => {
                let s = match *op {
                    Op::BindAny(s)
                    | Op::Connect(s, _)
                    | Op::ConnectClosed(s, _)
                    | Op::Disconnect(s)
                    | Op::Send(s, _)
                    | Op::SendTo(s, _, _)
                    | Op::SendToClosed(s, _, _)
                    | Op::Recv(s, ..)
                    | Op::SoError(s)
                    | Op::Shutdown(s, _)
                    | Op::Name(s)
                    | Op::Peer(s) => s,
                    Op::New(_) | Op::Close(_) => unreachable!(),
                };
                let Some(sock) = slots[s].as_ref() else {
                    out.push("no socket".into());
                    continue;
                };
                match *op {
                    Op::BindAny(_) => outcome(sock.bind(&SockAddr::from(loopback))),
                    Op::Connect(_, t) => match local(&slots, t) {
                        Some(a) => outcome(sock.connect(&a)),
                        None => "no address".into(),
                    },
                    Op::ConnectClosed(_, t) => match &closed[t] {
                        Some(a) => outcome(sock.connect(a)),
                        None => "no address".into(),
                    },
                    Op::Disconnect(_) => {
                        // An AF_UNSPEC address dissolves the association.
                        let unspec = {
                            let storage = socket2::SockAddrStorage::zeroed();
                            // SAFETY: a zeroed storage with an AF_UNSPEC family
                            // is a valid address of a family's length.
                            #[allow(unsafe_code)]
                            unsafe {
                                SockAddr::new(storage, size_of::<libc::sa_family_t>() as u32)
                            }
                        };
                        outcome(sock.connect(&unspec))
                    }
                    Op::Send(_, l) => match sock.send(&payload(i, LENS[l])) {
                        Ok(n) => format!("ok {n}"),
                        Err(e) => errno(&e),
                    },
                    Op::SendTo(_, t, l) => match local(&slots, t) {
                        Some(a) => match sock.send_to(&payload(i, LENS[l]), &a) {
                            Ok(n) => format!("ok {n}"),
                            Err(e) => errno(&e),
                        },
                        None => "no address".into(),
                    },
                    Op::SendToClosed(_, t, l) => match &closed[t] {
                        Some(a) => match sock.send_to(&payload(i, LENS[l]), a) {
                            Ok(n) => format!("ok {n}"),
                            Err(e) => errno(&e),
                        },
                        None => "no address".into(),
                    },
                    Op::Recv(_, b, peek, trunc) => {
                        let mut buf = vec![MaybeUninit::<u8>::uninit(); BUFS[b]];
                        let mut flags = libc::MSG_DONTWAIT;
                        if peek {
                            flags |= libc::MSG_PEEK;
                        }
                        if trunc {
                            flags |= libc::MSG_TRUNC;
                        }
                        let mut bufs = [MaybeUninitSlice::new(&mut buf)];
                        match sock.recv_from_vectored_with_flags(&mut bufs, flags) {
                            Ok((n, rflags, from)) => {
                                let copied = n.min(BUFS[b]);
                                // SAFETY: recv filled the first `copied` bytes.
                                #[allow(unsafe_code)]
                                let data: Vec<u8> = buf[..copied]
                                    .iter()
                                    .map(|b| unsafe { b.assume_init() })
                                    .collect();
                                let sum: u64 = data.iter().map(|b| u64::from(*b)).sum();
                                let from = from
                                    .as_socket()
                                    .map_or_else(|| "?".into(), |a| ports.name(&a));
                                format!(
                                    "ok {n} truncated {} from {from} sum {sum} head {:?}",
                                    rflags.is_truncated(),
                                    &data[..copied.min(8)]
                                )
                            }
                            Err(e) => errno(&e),
                        }
                    }
                    Op::SoError(_) => match sock.take_error() {
                        Ok(e) => format!("ok {:?}", e.and_then(|e| e.raw_os_error())),
                        Err(e) => errno(&e),
                    },
                    Op::Shutdown(_, how) => outcome(sock.shutdown(match how {
                        0 => std::net::Shutdown::Read,
                        1 => std::net::Shutdown::Write,
                        _ => std::net::Shutdown::Both,
                    })),
                    Op::Name(_) => match sock.local_addr() {
                        Ok(a) => format!(
                            "ok {}",
                            a.as_socket().map_or("?".into(), |a| ports.name(&a))
                        ),
                        Err(e) => errno(&e),
                    },
                    Op::Peer(_) => match sock.peer_addr() {
                        Ok(a) => format!(
                            "ok {}",
                            a.as_socket().map_or("?".into(), |a| ports.name(&a))
                        ),
                        Err(e) => errno(&e),
                    },
                    Op::New(_) | Op::Close(_) => unreachable!(),
                }
            }
        };
        out.push(o);
        if settle {
            compio::time::sleep(Duration::from_millis(10)).await;
        }
    }
    out
}

/// Runs `ops` on the kernel, outside any simulation: nothing in it waits,
/// so one poll finishes it.
fn run_real(fam: Fam, ops: &[Op]) -> Vec<String> {
    let mut fut = std::pin::pin!(run(fam, ops, false));
    match fut
        .as_mut()
        .poll(&mut std::task::Context::from_waker(std::task::Waker::noop()))
    {
        std::task::Poll::Ready(out) => out,
        std::task::Poll::Pending => unreachable!("the real run never waits"),
    }
}

#[test]
fn random_datagram_calls_match_the_real_network() {
    let (mut cases, mut noisy) = (0, 0);
    for seed in 11_u64..15 {
        let mut rng = Lcg(seed);
        for case in 0..600 {
            let (fam, ops) = ops(&mut rng, 30);
            let real = run_real(fam, &ops);
            // Other processes on the host may take a port a socket gave back:
            // a case the kernel answers differently twice is the host's.
            if run_real(fam, &ops) != real {
                noisy += 1;
                continue;
            }
            cases += 1;
            let sim_ops = ops.clone();
            let sim = Builder::new()
                .seed(case as u64)
                .build()
                .unwrap()
                .block_on(async move { run(fam, &sim_ops, true).await })
                .unwrap();
            for (i, (r, s)) in real.iter().zip(&sim).enumerate() {
                assert_eq!(
                    s,
                    r,
                    "seed {seed} case {case} ({fam:?}), op {i} {:?} differs: sim {s}, Linux {r}\nops and results (sim | Linux):\n{}",
                    ops[i],
                    ops[..=i]
                        .iter()
                        .enumerate()
                        .map(|(k, o)| format!("{k}: {o:?} -> {} | {}\n", sim[k], real[k]))
                        .collect::<String>()
                );
            }
        }
    }
    assert!(noisy * 20 < cases, "{noisy} noisy cases of {cases}");
}
