//! Configured network latency: global bounds and distribution, and per
//! link settings, with `--cfg compio_sim`.
#![cfg(all(compio_sim, target_os = "linux"))]

use std::cell::RefCell;
use std::rc::Rc;
use std::time::Duration;

use compio::BufResult;
use compio::net::UdpSocket;
use compio::time::sleep;
use compio_sim::machine::{self, Machine};
use compio_sim::net::{self, Group, Latency, LatencyDistribution};
use compio_sim::{Builder, process, time};

type Delays = Rc<RefCell<Vec<Duration>>>;

/// A machine named `name` whose UDP port 9 records how long each datagram
/// took: its payload is the time it was sent.
async fn probe_machine(name: &str, delays: Delays) -> Machine {
    let dc = machine::add_datacenter();
    let m = machine::add(name, dc);
    process::spawn_on(m, "probe", move || {
        let delays = delays.clone();
        async move {
            let socket = UdpSocket::bind("0.0.0.0:9").await.unwrap();
            loop {
                let BufResult(res, buf) = socket.recv_from(Vec::with_capacity(16)).await;
                res.unwrap();
                let sent = u64::from_le_bytes(buf[..8].try_into().unwrap());
                delays
                    .borrow_mut()
                    .push(time::elapsed() - Duration::from_nanos(sent));
            }
        }
    });
    sleep(Duration::from_millis(1)).await;
    m
}

/// Sends `n` datagrams to `m`, one every `gap`, so that none waits behind
/// another.
async fn send_probes(m: Machine, n: usize, gap: Duration) {
    let socket = UdpSocket::bind("0.0.0.0:0").await.unwrap();
    for _ in 0..n {
        let now = time::elapsed().as_nanos() as u64;
        socket
            .send_to(now.to_le_bytes().to_vec(), (m.ip(), 9))
            .await
            .0
            .unwrap();
        sleep(gap).await;
    }
}

/// The delays measured to a fresh probe machine for `n` datagrams.
async fn measure(name: &str, latency: Option<Latency>, n: usize, gap: Duration) -> Vec<Duration> {
    let delays = Delays::default();
    let m = probe_machine(name, delays.clone()).await;
    if let Some(latency) = latency {
        net::set_latency_between(Group::outside(), m, latency);
    }
    send_probes(m, n, gap).await;
    let delays = delays.borrow().clone();
    assert_eq!(delays.len(), n);
    delays
}

fn mean(delays: &[Duration]) -> Duration {
    delays.iter().sum::<Duration>() / delays.len() as u32
}

/// A fixed latency on a link gives every message exactly that delay.
#[compio_sim::test]
async fn a_fixed_link_latency_is_exact() {
    let fixed = Duration::from_millis(30);
    let delays = measure("probe", Some(Latency::fixed(fixed)), 50, fixed * 2).await;
    assert!(delays.iter().all(|d| *d == fixed), "{delays:?}");
}

/// A uniform global latency stays within its bounds, with its mean in the
/// middle.
#[compio_sim::test]
async fn a_uniform_latency_stays_within_bounds() {
    let (min, max) = (Duration::from_millis(10), Duration::from_millis(20));
    net::set_latency(Latency::new(min, max));
    let delays = measure("probe", None, 500, max * 2).await;
    assert!(delays.iter().all(|d| (min..=max).contains(d)));
    // 15 ms expected, with a deviation of 0.13 ms for the mean.
    let m = mean(&delays);
    assert!(
        (Duration::from_millis(14)..=Duration::from_millis(16)).contains(&m),
        "{m:?}"
    );
}

/// An exponential latency stays within its bounds and has the shape of
/// one: its extra over min has the configured mean, and half of it is
/// below ln 2 times the mean.
#[compio_sim::test]
async fn an_exponential_latency_has_a_long_tail() {
    let (min, max) = (Duration::from_millis(5), Duration::from_secs(1));
    let mean_extra = Duration::from_millis(10);
    let latency =
        Latency::new(min, max).distribution(LatencyDistribution::Exponential { mean: mean_extra });
    let delays = measure("probe", Some(latency), 1000, max + Duration::from_millis(1)).await;
    assert!(delays.iter().all(|d| (min..=max).contains(d)));
    let extra: Vec<Duration> = delays.iter().map(|d| *d - min).collect();
    // The bounds are over six standard deviations wide: the nightly sweep runs
    // this over 10000 new seeds, where four or five go wrong by chance. The
    // mean's deviation is 0.32 ms.
    let m = mean(&extra);
    assert!(
        (Duration::from_millis(8)..=Duration::from_millis(12)).contains(&m),
        "{m:?}"
    );
    let median = mean_extra.mul_f64(std::f64::consts::LN_2);
    // 500 expected, with a deviation of 16.
    let below = extra.iter().filter(|d| **d < median).count();
    assert!(
        (400..=600).contains(&below),
        "{below} of 1000 below the median"
    );
    // A long tail: some messages take several times the mean.
    assert!(extra.iter().any(|d| *d > mean_extra * 3));
}

/// A link's setting overrides the global one for that link only, and
/// `None` gives it back.
#[compio_sim::test]
async fn a_link_setting_overrides_the_global_one() {
    let (global, link) = (Duration::from_millis(1), Duration::from_millis(50));
    net::set_latency(Latency::fixed(global));
    let (near, far) = (Delays::default(), Delays::default());
    let a = probe_machine("near", near.clone()).await;
    let b = probe_machine("far", far.clone()).await;
    net::set_latency_between(Group::outside(), b, Latency::fixed(link));
    send_probes(a, 5, link * 2).await;
    send_probes(b, 5, link * 2).await;
    net::set_latency_between(Group::outside(), b, None);
    send_probes(b, 5, link * 2).await;
    assert_eq!(*near.borrow(), [global; 5]);
    assert_eq!(far.borrow()[..5], [link; 5]);
    assert_eq!(far.borrow()[5..], [global; 5]);
}

/// Latency is configuration, not a fault: `heal_all` keeps it, while it
/// ends the latency `add_latency` adds.
#[compio_sim::test]
async fn heal_all_keeps_configured_latency() {
    let delays = Delays::default();
    let m = probe_machine("probe", delays.clone()).await;
    let fixed = Duration::from_millis(20);
    net::set_latency_between(Group::outside(), m, Latency::fixed(fixed));
    net::add_latency(Group::outside(), m, Duration::from_millis(5));
    send_probes(m, 1, fixed * 2).await;
    net::heal_all();
    send_probes(m, 1, fixed * 2).await;
    assert_eq!(*delays.borrow(), [fixed + Duration::from_millis(5), fixed]);
}

/// The builder's distribution applies to every message from the start.
#[test]
fn the_builder_sets_the_distribution() {
    compio_sim::on_fresh_thread(|| {
        let mut sim = Builder::new()
            .net_latency(Duration::from_millis(1), Duration::from_secs(1))
            .net_latency_distribution(LatencyDistribution::Exponential {
                mean: Duration::from_millis(2),
            })
            .build()
            .unwrap();
        let delays = sim
            .block_on(measure("probe", None, 300, Duration::from_millis(1001)))
            .unwrap();
        // Uniform would give about 500 ms; the exponential about 3 ms.
        let m = mean(&delays);
        assert!(m < Duration::from_millis(10), "{m:?}");
    });
}

/// The default distribution, named or not, draws what seeds drew before.
#[test]
fn the_default_draws_as_before() {
    let digest = |named: bool| {
        compio_sim::on_fresh_thread(move || {
            let mut builder = Builder::new();
            builder.seed(5);
            if named {
                builder.net_latency_distribution(LatencyDistribution::Uniform);
            }
            let mut sim = builder.build().unwrap();
            sim.block_on(measure("probe", None, 20, Duration::from_millis(1)))
                .unwrap();
            sim.trace().digest()
        })
    };
    assert_eq!(digest(false), digest(true));
}
