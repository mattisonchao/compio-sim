//! The simulated network's Unix sockets against the real ones: random
//! sequences of calls on stream and datagram sockets (bind to an abstract
//! name or autobind, listen, connect, accept, send and sendto, receives
//! with peek, shutdown, close, names and pending errors) run outside any
//! simulation and inside one, through libc in both, and every result must
//! match. A stream read may be short in the simulation, so reads are
//! gathered. Sockets don't block, so the real run never waits. Abstract names
//! carry a prefix unique to the run, and autobound names are named by the
//! order they first appeared. With `--cfg compio_sim` on Linux.
#![cfg(all(compio_sim, target_os = "linux"))]

use std::future::Future;
use std::mem::MaybeUninit;
use std::time::Duration;

use compio_sim::Builder;
use socket2::{Domain, SockAddr, SockAddrStorage, Socket, Type};

const SLOTS: usize = 4;
const NAMES: usize = 3;
const LENS: [usize; 4] = [0, 1, 5, 300];
const BUFS: [usize; 4] = [0, 1, 4, 512];

#[derive(Clone, Copy, Debug)]
enum Op {
    New(usize, bool),
    Bind(usize, usize),
    BindAuto(usize),
    Listen(usize),
    Connect(usize, usize),
    Accept(usize, usize),
    Send(usize, usize),
    SendTo(usize, usize, usize),
    Recv(usize, usize, bool),
    Shutdown(usize, u8),
    Close(usize),
    Name(usize),
    Peer(usize),
    SoError(usize),
}

/// A small generator, so the sequences don't depend on the simulation.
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

fn ops(rng: &mut Lcg, n: usize) -> Vec<Op> {
    (0..n)
        .map(|_| {
            let s = rng.below(SLOTS);
            let t = rng.below(SLOTS);
            let k = rng.below(NAMES);
            match rng.below(16) {
                0 | 1 => Op::New(s, rng.below(2) == 0),
                2 => Op::Bind(s, k),
                3 => Op::BindAuto(s),
                4 => Op::Listen(s),
                5 | 6 => Op::Connect(s, k),
                7 => Op::Accept(s, t),
                8 | 9 => Op::Send(s, rng.below(LENS.len())),
                10 => Op::SendTo(s, k, rng.below(LENS.len())),
                11 | 12 => Op::Recv(s, rng.below(BUFS.len()), rng.below(4) == 0),
                13 => match rng.below(3) {
                    0 => Op::Shutdown(s, rng.below(3) as u8),
                    1 => Op::Close(s),
                    _ => Op::SoError(s),
                },
                14 => Op::Name(s),
                _ => Op::Peer(s),
            }
        })
        .collect()
}

/// The abstract name `k` of this run.
fn abstract_name(prefix: &str, k: usize) -> SockAddr {
    SockAddr::unix(format!("\0{prefix}-{k}")).unwrap()
}

/// The address of a Unix socket that names only the family: `bind` with it
/// autobinds an abstract name.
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

/// Names a Unix address the same way on both sides: one of this run's
/// names, an autobound name by the order it first appeared, or none.
fn show(prefix: &str, autos: &mut Vec<Vec<u8>>, a: &SockAddr) -> String {
    if let Some(name) = a.as_abstract_namespace() {
        let mine = format!("{prefix}-");
        if let Some(k) = name.strip_prefix(mine.as_bytes()) {
            return format!("n{}", String::from_utf8_lossy(k));
        }
        let i = autos.iter().position(|n| n == name).unwrap_or_else(|| {
            autos.push(name.to_vec());
            autos.len() - 1
        });
        return format!("auto{i} ({} bytes)", name.len());
    }
    if a.is_unnamed() {
        return "unnamed".into();
    }
    format!("other {:?}", a.as_pathname())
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

/// The bytes op `i` sends: they tell sends apart.
fn payload(i: usize, len: usize) -> Vec<u8> {
    (0..len).map(|k| (i * 31 + k) as u8).collect()
}

/// Runs `ops` on whatever the calls reach: the kernel outside a simulation,
/// the simulated machine inside. `settle` lets what is on its way arrive
/// between calls.
async fn run(prefix: &str, ops: &[Op], settle: bool) -> Vec<String> {
    let mut slots: Vec<Option<Socket>> = (0..SLOTS).map(|_| None).collect();
    let mut autos = Vec::new();
    let mut out = Vec::new();
    for (i, op) in ops.iter().enumerate() {
        let o = match *op {
            Op::New(s, stream) => {
                let ty = if stream { Type::STREAM } else { Type::DGRAM };
                match Socket::new(Domain::UNIX, ty.nonblocking(), None) {
                    Ok(sock) => {
                        slots[s] = Some(sock);
                        "ok".into()
                    }
                    Err(e) => errno(&e),
                }
            }
            Op::Close(s) => format!("closed {}", slots[s].take().is_some()),
            Op::Accept(s, t) => match slots[s].as_ref() {
                None => "no socket".into(),
                Some(sock) => match sock.accept() {
                    Ok((conn, from)) => {
                        conn.set_nonblocking(true).unwrap();
                        let from = show(prefix, &mut autos, &from);
                        slots[t] = Some(conn);
                        format!("ok from {from}")
                    }
                    Err(e) => errno(&e),
                },
            },
            Op::Bind(s, _)
            | Op::BindAuto(s)
            | Op::Listen(s)
            | Op::Connect(s, _)
            | Op::Send(s, _)
            | Op::SendTo(s, _, _)
            | Op::Recv(s, _, _)
            | Op::Shutdown(s, _)
            | Op::Name(s)
            | Op::Peer(s)
            | Op::SoError(s) => {
                let Some(sock) = slots[s].as_ref() else {
                    out.push("no socket".into());
                    continue;
                };
                match *op {
                    Op::Bind(_, k) => outcome(sock.bind(&abstract_name(prefix, k))),
                    Op::BindAuto(_) => outcome(sock.bind(&family_only())),
                    // A backlog the cases never fill: the simulation doesn't model one
                    // (#181).
                    Op::Listen(_) => outcome(sock.listen(128)),
                    Op::Connect(_, k) => outcome(sock.connect(&abstract_name(prefix, k))),
                    Op::Send(_, l) => match sock.send(&payload(i, LENS[l])) {
                        Ok(n) => format!("ok {n}"),
                        Err(e) => errno(&e),
                    },
                    Op::SendTo(_, k, l) => {
                        match sock.send_to(&payload(i, LENS[l]), &abstract_name(prefix, k)) {
                            Ok(n) => format!("ok {n}"),
                            Err(e) => errno(&e),
                        }
                    }
                    Op::Recv(_, b, peek) => {
                        let stream = sock.r#type().is_ok_and(|ty| ty == Type::STREAM);
                        let flags = libc::MSG_DONTWAIT | if peek { libc::MSG_PEEK } else { 0 };
                        // A stream read may return part of what is there (the
                        // simulation draws how much): a read gathers until the
                        // buffer is full or nothing is left, and a peek shows
                        // only its first byte.
                        let mut data = Vec::new();
                        let mut first = None;
                        loop {
                            let room = BUFS[b] - data.len();
                            let mut buf = vec![MaybeUninit::<u8>::uninit(); room];
                            match sock.recv_from_with_flags(&mut buf, flags) {
                                Ok((n, from)) => {
                                    let got = n.min(room);
                                    // SAFETY: recv filled the first `got` bytes.
                                    #[allow(unsafe_code)]
                                    data.extend(
                                        buf[..got].iter().map(|b| unsafe { b.assume_init() }),
                                    );
                                    let r = (n, show(prefix, &mut autos, &from));
                                    first.get_or_insert(r);
                                    if !stream || peek || got == 0 || data.len() == BUFS[b] {
                                        break;
                                    }
                                }
                                Err(e) if first.is_none() => {
                                    first = Some((usize::MAX, errno(&e)));
                                    break;
                                }
                                Err(_) => break,
                            }
                        }
                        match first {
                            Some((usize::MAX, e)) => e,
                            Some((n, from)) if stream && peek => {
                                format!("ok peeked {} first {:?} from {from}", n > 0, data.first())
                            }
                            Some((n, from)) => {
                                let n = if stream { data.len() } else { n };
                                let sum: u64 = data.iter().map(|b| u64::from(*b)).sum();
                                format!("ok {n} from {from} sum {sum}")
                            }
                            None => unreachable!(),
                        }
                    }
                    Op::Shutdown(_, how) => outcome(sock.shutdown(match how {
                        0 => std::net::Shutdown::Read,
                        1 => std::net::Shutdown::Write,
                        _ => std::net::Shutdown::Both,
                    })),
                    Op::Name(_) => match sock.local_addr() {
                        Ok(a) => format!("ok {}", show(prefix, &mut autos, &a)),
                        Err(e) => errno(&e),
                    },
                    Op::Peer(_) => match sock.peer_addr() {
                        Ok(a) => format!("ok {}", show(prefix, &mut autos, &a)),
                        Err(e) => errno(&e),
                    },
                    Op::SoError(_) => match sock.take_error() {
                        Ok(e) => format!("ok {:?}", e.and_then(|e| e.raw_os_error())),
                        Err(e) => errno(&e),
                    },
                    _ => unreachable!(),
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
fn run_real(prefix: &str, ops: &[Op]) -> Vec<String> {
    let mut fut = std::pin::pin!(run(prefix, ops, false));
    match fut
        .as_mut()
        .poll(&mut std::task::Context::from_waker(std::task::Waker::noop()))
    {
        std::task::Poll::Ready(out) => out,
        std::task::Poll::Pending => unreachable!("the real run never waits"),
    }
}

#[test]
fn random_unix_socket_calls_match_the_real_kernel() {
    for seed in 21_u64..25 {
        let mut rng = Lcg(seed);
        for case in 0..600 {
            let ops = ops(&mut rng, 40);
            let prefix = format!("csim-{}-{seed}-{case}", std::process::id());
            let real = run_real(&prefix, &ops);
            let sim_ops = ops.clone();
            let sim_prefix = prefix.clone();
            let sim = Builder::new()
                .seed(case as u64)
                .build()
                .unwrap()
                .block_on(async move { run(&sim_prefix, &sim_ops, true).await })
                .unwrap();
            for (i, (r, s)) in real.iter().zip(&sim).enumerate() {
                assert_eq!(
                    s,
                    r,
                    "seed {seed} case {case}, op {i} {:?} differs: sim {s}, Linux {r}\nops and results (sim | Linux):\n{}",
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
}
