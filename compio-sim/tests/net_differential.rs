//! The simulated network against the real one: random sequences of socket
//! calls (create, bind, listen, connect, shutdown, close, options and
//! names) run on loopback outside any simulation and inside one, through
//! libc in both, and every result must match, errno included. Port numbers
//! differ between the two, so each is named by the order it first appeared.
//! With `--cfg compio_sim` on Linux.
#![cfg(all(compio_sim, target_os = "linux"))]

use std::collections::BTreeMap;
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};

use compio_sim::Builder;
use socket2::{Domain, SockAddr, Socket, Type};

#[derive(Clone, Copy, Debug)]
enum Fam {
    V4,
    V6,
}

#[derive(Clone, Debug)]
enum Op {
    /// A new socket in slot `s`, replacing (and closing) what was there.
    New(usize, Fam, bool),
    /// Bind slot `s` to port 0 of its loopback, or to the address slot `t`
    /// has, or to the wildcard with slot `t`'s port.
    BindAny(usize),
    BindSame(usize, usize),
    BindWildcard(usize, usize),
    Listen(usize),
    /// Connect slot `s` to the address slot `t` has.
    Connect(usize, usize),
    Shutdown(usize, u8),
    Close(usize),
    ReuseAddr(usize, bool),
    ReusePort(usize, bool),
    V6Only(usize, bool),
    Name(usize),
    Peer(usize),
}

const SLOTS: usize = 4;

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
    let mut v = Vec::new();
    // One family per case: how IPv4 and IPv6 sockets share ports and reach
    // each other (dual stack) is pinned by conformance cases instead.
    let fam = if rng.below(2) == 0 { Fam::V4 } else { Fam::V6 };
    for _ in 0..n {
        let s = rng.below(SLOTS);
        let t = rng.below(SLOTS);
        v.push(match rng.below(14) {
            0 | 1 => Op::New(s, fam, rng.below(2) == 0),
            2 | 3 => Op::BindAny(s),
            4 => Op::BindSame(s, t),
            5 => Op::BindWildcard(s, t),
            6 => Op::Listen(s),
            7 | 8 => Op::Connect(s, t),
            9 => Op::Shutdown(s, rng.below(3) as u8),
            10 => Op::Close(s),
            11 => match rng.below(3) {
                0 => Op::ReuseAddr(s, rng.below(2) == 0),
                1 => Op::ReusePort(s, rng.below(2) == 0),
                _ => Op::V6Only(s, rng.below(2) == 0),
            },
            12 => Op::Name(s),
            _ => Op::Peer(s),
        });
    }
    v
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

fn outcome<T: std::fmt::Debug>(r: std::io::Result<T>) -> String {
    match r {
        Ok(v) => format!("ok {v:?}"),
        Err(e) => format!("errno {:?}", e.raw_os_error()),
    }
}

/// The result of a bind to port 0, marked as one: see [`host_port_zero`].
fn port_zero(result: String) -> String {
    format!("port 0: {result}")
}

/// Whether Linux failed a bind to port 0 with `EADDRINUSE`. The kernel then
/// found no free port to pick, because of what else the host holds: not
/// the model's to match.
fn host_port_zero(real: &str) -> bool {
    real == port_zero(format!("errno {:?}", Some(libc::EADDRINUSE)))
}

/// Runs `ops` on whatever network the calls reach: the kernel outside a
/// simulation, the simulated one inside.
async fn run(ops: &[Op], settle: bool) -> Vec<String> {
    let mut slots: Vec<Option<(Socket, Fam)>> = (0..SLOTS).map(|_| None).collect();
    // TCP sockets shut down before they connected: see `Op::Listen`.
    let mut shut_idle = [false; SLOTS];
    let mut ports = Ports::default();
    let loopback = |fam: Fam| -> SocketAddr {
        match fam {
            Fam::V4 => (Ipv4Addr::LOCALHOST, 0).into(),
            Fam::V6 => (Ipv6Addr::LOCALHOST, 0).into(),
        }
    };
    let local = |slots: &[Option<(Socket, Fam)>], t: usize| -> Option<SocketAddr> {
        slots[t].as_ref()?.0.local_addr().ok()?.as_socket()
    };
    let mut out = Vec::new();
    for op in ops {
        let o = match *op {
            Op::New(s, fam, stream) => {
                shut_idle[s] = false;
                let domain = match fam {
                    Fam::V4 => Domain::IPV4,
                    Fam::V6 => Domain::IPV6,
                };
                let ty = if stream { Type::STREAM } else { Type::DGRAM };
                match Socket::new(domain, ty, None) {
                    Ok(sock) => {
                        slots[s] = Some((sock, fam));
                        "ok ()".to_owned()
                    }
                    Err(e) => {
                        slots[s] = None;
                        outcome::<()>(Err(e))
                    }
                }
            }
            Op::Close(s) => {
                shut_idle[s] = false;
                format!("closed {}", slots[s].take().is_some())
            }
            _ => {
                let s = match op {
                    Op::BindAny(s)
                    | Op::BindSame(s, _)
                    | Op::BindWildcard(s, _)
                    | Op::Listen(s)
                    | Op::Connect(s, _)
                    | Op::Shutdown(s, _)
                    | Op::ReuseAddr(s, _)
                    | Op::ReusePort(s, _)
                    | Op::V6Only(s, _)
                    | Op::Name(s)
                    | Op::Peer(s) => *s,
                    _ => unreachable!(),
                };
                let Some((sock, fam)) = slots[s].as_ref() else {
                    out.push("no socket".into());
                    continue;
                };
                let fam = *fam;
                match *op {
                    Op::BindAny(_) => port_zero(outcome(sock.bind(&SockAddr::from(loopback(fam))))),
                    // A port of the other type is in another port space, where
                    // anything else on the host may hold it.
                    Op::BindSame(_, t) | Op::BindWildcard(_, t)
                        if slots[t].as_ref().is_some_and(|(other, _)| {
                            other.r#type().ok() != sock.r#type().ok()
                        }) =>
                    {
                        "skipped other type".into()
                    }
                    Op::BindSame(_, t) => match local(&slots, t) {
                        Some(a) => outcome(sock.bind(&SockAddr::from(a))),
                        None => "no address".into(),
                    },
                    Op::BindWildcard(_, t) => match local(&slots, t) {
                        Some(a) => {
                            let ip = match fam {
                                Fam::V4 => std::net::IpAddr::from(Ipv4Addr::UNSPECIFIED),
                                Fam::V6 => std::net::IpAddr::from(Ipv6Addr::UNSPECIFIED),
                            };
                            let r =
                                outcome(sock.bind(&SockAddr::from(SocketAddr::new(ip, a.port()))));
                            if a.port() == 0 { port_zero(r) } else { r }
                        }
                        None => "no address".into(),
                    },
                    // A listener keeps a shutdown recorded before it listened and
                    // gives it to the connections it accepts; that isn't modelled.
                    Op::Listen(_) if shut_idle[s] => "skipped listen after shutdown".into(),
                    Op::Listen(_) => outcome(sock.listen(8)),
                    // A TCP socket that connects to itself (#150) is pinned by the
                    // conformance suite instead: on the real network its
                    // connection ends in a TIME_WAIT that outlives the case, and
                    // a later case may be given that port.
                    Op::Connect(_, t)
                        if sock.r#type().is_ok_and(|ty| ty == Type::STREAM)
                            && (t == s
                                || local(&slots, t).is_some_and(|a| {
                                    a.port() != 0
                                        && local(&slots, s).is_some_and(|me| me.port() == a.port())
                                })) =>
                    {
                        "skipped self-connect".into()
                    }
                    Op::Connect(_, t) => match local(&slots, t) {
                        Some(a) => outcome(sock.connect(&SockAddr::from(a))),
                        None => "no address".into(),
                    },
                    Op::Shutdown(_, how) => {
                        let r = sock.shutdown(match how {
                            0 => std::net::Shutdown::Read,
                            1 => std::net::Shutdown::Write,
                            _ => std::net::Shutdown::Both,
                        });
                        if sock.r#type().is_ok_and(|ty| ty == Type::STREAM)
                            && r.as_ref()
                                .is_err_and(|e| e.raw_os_error() == Some(libc::ENOTCONN))
                        {
                            shut_idle[s] = true;
                        }
                        outcome(r)
                    }
                    // Sockets sharing an address through SO_REUSEADDR are left out:
                    // for TCP, io_uring and polling disagreed on it when it was
                    // pinned; UDP sharing isn't modelled (#175).
                    Op::ReuseAddr(_, on) => format!("skipped reuseaddr {on}"),
                    Op::ReusePort(_, on) => outcome(sock.set_reuse_port(on)),
                    Op::V6Only(_, on) => outcome(sock.set_only_v6(on)),
                    Op::Name(_) => match sock.local_addr() {
                        Ok(a) => match a.as_socket() {
                            Some(a) => format!("ok {}", ports.name(&a)),
                            None => "ok unnamed".into(),
                        },
                        Err(e) => outcome::<()>(Err(e)),
                    },
                    Op::Peer(_) => match sock.peer_addr() {
                        Ok(a) => match a.as_socket() {
                            Some(a) => format!("ok {}", ports.name(&a)),
                            None => "ok unnamed".into(),
                        },
                        Err(e) => outcome::<()>(Err(e)),
                    },
                    Op::New(..) | Op::Close(_) => unreachable!(),
                }
            }
        };
        out.push(o);
        // Let what is on its way arrive, as it has on a real loopback by the
        // time the next call is made.
        if settle {
            compio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    }
    out
}

#[test]
fn random_socket_calls_match_the_real_network() {
    let (mut cases, mut noisy, mut port_zero_skips) = (0, 0, 0);
    for seed in [5_u64, 6] {
        let mut rng = Lcg(seed);
        for case in 0..1000 {
            let ops = ops(&mut rng, 30);
            let real = run_real(&ops);
            // Other processes on the host may take a port a socket gave back
            // between two calls: a case the kernel answers differently twice
            // is the host's, not the model's, and is left out.
            if run_real(&ops) != real {
                noisy += 1;
                continue;
            }
            cases += 1;
            let sim_ops = ops.clone();
            let sim = Builder::new()
                .seed(case as u64)
                .build()
                .unwrap()
                .block_on(async move { run(&sim_ops, true).await })
                .unwrap();
            for (i, (r, s)) in real.iter().zip(&sim).enumerate() {
                // What follows depends on the port Linux could not pick.
                if s != r && host_port_zero(r) {
                    eprintln!(
                        "seed {seed} case {case}: skipped from op {i} {:?}: Linux found no free \
                         port for a bind to port 0 (EADDRINUSE), the simulation {s}",
                        ops[i]
                    );
                    port_zero_skips += 1;
                    break;
                }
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
    assert!(noisy * 20 < cases, "{noisy} noisy cases of {cases}");
    assert!(
        port_zero_skips * 100 <= cases,
        "{port_zero_skips} of {cases} cases skipped for EADDRINUSE on a bind to port 0, over 1%"
    );
}

/// Runs `ops` on the kernel, outside any simulation: nothing in it waits,
/// so one poll finishes it.
fn run_real(ops: &[Op]) -> Vec<String> {
    let mut fut = std::pin::pin!(run(ops, false));
    match fut
        .as_mut()
        .poll(&mut std::task::Context::from_waker(std::task::Waker::noop()))
    {
        std::task::Poll::Ready(out) => out,
        std::task::Poll::Pending => unreachable!("the real run never waits"),
    }
}
