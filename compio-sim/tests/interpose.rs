//! libc interposition: clocks, entropy and escapes, with `--cfg compio_sim`
//! on Linux.
#![cfg(all(compio_sim, target_os = "linux"))]
#![allow(
    clippy::disallowed_methods,
    reason = "checks the real clocks, sleeps and threads inside a simulation"
)]

use std::collections::{HashMap, HashSet};
use std::hash::{BuildHasher, RandomState};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use compio::time::sleep;
use compio_sim::{Builder, Error, Escapes, Event, Sim, runner};
use rand::RngExt;

fn sim(seed: u64) -> Sim {
    Builder::new().seed(seed).build().unwrap()
}

/// Runs `f` in a fresh simulation with `seed` on a new thread, as the runner
/// does, and returns its result.
fn on_new_thread<T: Send + 'static>(seed: u64, f: fn() -> T) -> T {
    thread::spawn(move || sim(seed).block_on(async move { f() }).unwrap())
        .join()
        .unwrap()
}

#[test]
fn std_instant_follows_virtual_time() {
    let mut sim = sim(0);
    sim.block_on(async {
        let start = Instant::now();
        let compio_start = compio::time::Instant::now().into_std();
        assert_eq!(start, compio_start);
        sleep(Duration::from_secs(3600)).await;
        assert_eq!(start.elapsed(), Duration::from_secs(3600));
        assert_eq!(Instant::now(), compio::time::Instant::now().into_std());
    })
    .unwrap();
}

#[test]
fn every_simulation_starts_at_the_same_instant() {
    let a = sim(1).block_on(async { Instant::now() }).unwrap();
    let b = sim(2).block_on(async { Instant::now() }).unwrap();
    assert_eq!(a, b);
}

#[test]
fn system_time_starts_at_the_wall_clock_epoch() {
    let start = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000_000);
    let mut sim = Builder::new().wall_clock(start).build().unwrap();
    sim.block_on(async move {
        assert_eq!(SystemTime::now(), start);
        sleep(Duration::from_millis(1500)).await;
        assert_eq!(SystemTime::now(), start + Duration::from_millis(1500));
    })
    .unwrap();
}

#[test]
fn system_time_follows_the_skew_of_the_machine() {
    let start = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000_000);
    let mut sim = Builder::new().wall_clock(start).build().unwrap();
    sim.block_on(async move {
        let seen = std::rc::Rc::new(std::cell::Cell::new(None));
        let report = seen.clone();
        let p = compio_sim::process::spawn("skewed", move || {
            let report = report.clone();
            async move {
                sleep(Duration::from_secs(1)).await;
                report.set(Some((SystemTime::now(), Instant::now())));
            }
        });
        compio_sim::time::set_clock_skew(p.machine(), -250_000_000);
        let before = Instant::now();
        sleep(Duration::from_secs(2)).await;
        let (wall, mono) = seen.get().unwrap();
        assert_eq!(wall, start + Duration::from_millis(750));
        // The monotonic clock does not skew, nor does the code outside.
        assert_eq!(mono, before + Duration::from_secs(1));
        assert_eq!(SystemTime::now(), start + Duration::from_secs(2));
    })
    .unwrap();
}

#[test]
fn system_time_defaults_to_2025() {
    let now = sim(0).block_on(async { SystemTime::now() }).unwrap();
    assert_eq!(
        now,
        SystemTime::UNIX_EPOCH + Duration::from_secs(1_735_689_600)
    );
}

#[test]
fn clocks_outside_a_simulation_are_real() {
    let _sim = sim(0);
    let now = SystemTime::now();
    assert!(now > SystemTime::UNIX_EPOCH + Duration::from_secs(1_750_000_000));
}

#[test]
fn hash_map_order_replays_from_the_seed() {
    fn order() -> Vec<u32> {
        let map: HashMap<u32, ()> = (0..64).map(|k| (k, ())).collect();
        map.into_keys().collect()
    }
    assert_eq!(on_new_thread(7, order), on_new_thread(7, order));
    // Different seeds give different keys, so (almost surely) another order.
    assert_ne!(on_new_thread(7, order), on_new_thread(8, order));
}

#[test]
fn random_state_replays_from_the_seed() {
    fn hash() -> u64 {
        RandomState::new().hash_one("compio-sim")
    }
    assert_eq!(on_new_thread(3, hash), on_new_thread(3, hash));
}

#[test]
fn rand_thread_rng_replays_from_the_seed() {
    fn draws() -> Vec<u64> {
        let mut rng = rand::rng();
        (0..8).map(|_| rng.random()).collect()
    }
    assert_eq!(on_new_thread(11, draws), on_new_thread(11, draws));
    assert_ne!(on_new_thread(11, draws), on_new_thread(12, draws));
}

#[test]
fn getrandom_replays_and_is_recorded() {
    fn bytes() -> [u8; 40] {
        let mut buf = [0; 40];
        getrandom::fill(&mut buf).unwrap();
        buf
    }
    assert_eq!(on_new_thread(5, bytes), on_new_thread(5, bytes));
    let mut sim = sim(5);
    sim.block_on(async { bytes() }).unwrap();
    assert!(sim.trace().events().contains(&Event::Entropy { len: 40 }));
}

#[test]
fn getrandom_outside_a_simulation_is_real() {
    let _sim = sim(0);
    let mut a = [0; 32];
    let mut b = [0; 32];
    getrandom::fill(&mut a).unwrap();
    getrandom::fill(&mut b).unwrap();
    assert_ne!(a, b);
}

#[test]
fn runner_replays_hash_map_order() {
    // The order decides how long to sleep, so it shows in the trace.
    runner::Config::default()
        .seeds(0..4)
        .check_determinism(true)
        .run("hash_map_order", || async {
            let set: HashSet<u64> = (0..32).collect();
            for key in set.into_iter().take(4) {
                sleep(Duration::from_millis(key)).await;
            }
        });
}

#[test]
fn opening_a_real_file_fails_the_run() {
    let mut sim = sim(0);
    let result = sim.block_on(async { std::fs::File::open("/etc/hostname").map(drop) });
    let Err(Error::Escape(escape)) = result else {
        panic!("expected an escape, got {result:?}");
    };
    assert_eq!(escape.call, "open");
    assert!(escape.detail.contains("/etc/hostname"), "{escape}");
    assert!(escape.backtrace.contains("opening_a_real_file"), "{escape}");
}

#[test]
fn a_denied_call_fails_with_eperm() {
    let mut sim = sim(0);
    let mut error = None;
    let _ = sim.block_on(async {
        // The world models no netlink sockets, so this one would be real.
        error = socket2::Socket::new(
            socket2::Domain::from(libc::AF_NETLINK),
            socket2::Type::RAW,
            None,
        )
        .err();
    });
    assert_eq!(error.unwrap().kind(), std::io::ErrorKind::PermissionDenied);
}

#[test]
fn spawning_a_thread_fails_the_run() {
    let mut sim = sim(0);
    let result = sim.block_on(async { thread::Builder::new().spawn(|| ()).map(drop) });
    let Err(Error::Escape(escape)) = result else {
        panic!("expected an escape, got {result:?}");
    };
    assert_eq!(escape.call, "pthread_create");
}

#[test]
fn real_sockets_and_sleeps_are_escapes() {
    for (call, body) in [
        (
            "socket",
            // The world models no netlink sockets, so this one would be real.
            (|| {
                drop(socket2::Socket::new(
                    socket2::Domain::from(libc::AF_NETLINK),
                    socket2::Type::RAW,
                    None,
                ))
            }) as fn(),
        ),
        ("nanosleep", || thread::sleep(Duration::from_secs(3600))),
        ("getaddrinfo", || {
            use std::net::ToSocketAddrs;
            drop(("example.invalid", 80).to_socket_addrs());
        }),
    ] {
        let real = Instant::now();
        let result = sim(0).block_on(async { body() });
        match result {
            Err(Error::Escape(escape)) => assert_eq!(escape.call, call),
            other => panic!("expected an escape of `{call}`, got {other:?}"),
        }
        // A denied sleep returns at once, in real time too.
        assert!(real.elapsed() < Duration::from_secs(60));
    }
}

#[test]
fn allowed_calls_reach_the_kernel() {
    let mut sim = Builder::new()
        .escapes(Escapes::fail().allow("open"))
        .build()
        .unwrap();
    let opened = sim
        .block_on(async { std::fs::File::open("/proc/self/stat").is_ok() })
        .unwrap();
    assert!(opened);
}

#[test]
fn warnings_let_escapes_through() {
    let mut sim = Builder::new().escapes(Escapes::warn()).build().unwrap();
    let opened = sim
        .block_on(async { std::fs::File::open("/proc/self/stat").is_ok() })
        .unwrap();
    assert!(opened);
}

#[test]
fn real_io_outside_a_simulation_is_not_an_escape() {
    let mut sim = sim(0);
    std::fs::File::open("/proc/self/stat").unwrap();
    sim.block_on(async {}).unwrap();
    std::fs::File::open("/proc/self/stat").unwrap();
}

#[test]
fn simulated_io_is_not_an_escape() {
    let mut sim = sim(0);
    sim.block_on(async {
        let listener = compio::net::TcpListener::bind("10.0.0.1:80").await.unwrap();
        let file = compio::fs::File::create("/data").await.unwrap();
        drop((listener, file));
        compio::runtime::spawn_blocking(|| 1).await.unwrap();
    })
    .unwrap();
}
