//! A machine with no power answers nothing, with `--cfg compio_sim`: what
//! reaches it waits, as TCP retransmits it, until it boots, and datagrams
//! are lost.
#![cfg(all(compio_sim, target_os = "linux"))]

use std::io;
use std::time::Duration;

use compio::BufResult;
use compio::io::{AsyncRead, AsyncWrite, AsyncWriteExt};
use compio::net::{TcpListener, TcpStream, UdpSocket};
use compio::time::{sleep, timeout};
use compio_sim::machine::Machine;
use compio_sim::{Builder, Sim, machine, process};

fn sim(seed: u64) -> Sim {
    Builder::new().seed(seed).build().unwrap()
}

/// A machine named `server` that accepts TCP connections on port 80 and
/// keeps them, and holds UDP port 53 without reading.
async fn server() -> Machine {
    let dc = machine::add_datacenter();
    let m = machine::add("server", dc);
    process::spawn_on(m, "server", || async {
        let listener = TcpListener::bind("0.0.0.0:80").await.unwrap();
        let _udp = UdpSocket::bind("0.0.0.0:53").await.unwrap();
        let mut held = Vec::new();
        loop {
            held.push(listener.accept().await.unwrap().0);
        }
    });
    sleep(Duration::from_millis(1)).await;
    m
}

#[test]
fn a_connect_to_a_machine_with_no_power_waits() {
    for seed in 0..4 {
        sim(seed)
            .block_on(async {
                let m = server().await;
                machine::kill(m);
                let waited =
                    timeout(Duration::from_secs(60), TcpStream::connect("server:80")).await;
                assert!(waited.is_err(), "the connect ended: {waited:?}");
            })
            .unwrap();
    }
}

#[test]
fn data_to_a_machine_with_no_power_draws_a_reset_once_it_boots() {
    for seed in 0..4 {
        sim(seed)
            .block_on(async {
                let m = server().await;
                let mut conn = TcpStream::connect("server:80").await.unwrap();
                machine::kill(m);
                conn.write_all(b"while down".to_vec()).await.0.unwrap();
                // No socket answers while the power is off: writes go on.
                sleep(Duration::from_secs(30)).await;
                let BufResult(res, _) = conn.write(b"still".to_vec()).await;
                assert_eq!(res.unwrap(), 5);
                // The machine boots knowing nothing of the connection: what
                // was sent reaches it and draws a reset.
                machine::reboot(m);
                let BufResult(res, _) =
                    timeout(Duration::from_secs(1), conn.read(Vec::with_capacity(8)))
                        .await
                        .expect("the reset arrives");
                assert_eq!(res.unwrap_err().kind(), io::ErrorKind::ConnectionReset);
            })
            .unwrap();
    }
}

#[test]
fn a_datagram_to_a_machine_with_no_power_is_lost_without_a_refusal() {
    sim(0)
        .block_on(async {
            let m = server().await;
            machine::kill(m);
            let udp = UdpSocket::bind("0.0.0.0:0").await.unwrap();
            udp.connect("server:53").await.unwrap();
            udp.send(vec![1]).await.0.unwrap();
            sleep(Duration::from_secs(1)).await;
            let BufResult(res, _) = udp.send(vec![2]).await;
            assert_eq!(res.unwrap(), 1);
            // Nor does the datagram arrive after it boots.
            machine::reboot(m);
            sleep(Duration::from_secs(1)).await;
            let BufResult(res, _) = udp.send(vec![3]).await;
            assert_eq!(res.unwrap(), 1);
        })
        .unwrap();
}

/// What the server reads within 20 s after a client wrote `request` while
/// a partition held it, then was taken down by `down`, then the partition
/// healed.
fn read_after_the_client_went_down(down: fn(Machine, compio_sim::process::Process)) -> String {
    use std::cell::RefCell;
    use std::rc::Rc;
    let out = Rc::new(RefCell::new(String::new()));
    let o = out.clone();
    sim(0)
        .block_on(async move {
            let dc = machine::add_datacenter();
            let s = machine::add("server", dc);
            let c = machine::add("client", dc);
            let o2 = o.clone();
            process::spawn_on(s, "server", move || {
                let o = o2.clone();
                async move {
                    let listener = TcpListener::bind("0.0.0.0:80").await.unwrap();
                    let (mut conn, _) = listener.accept().await.unwrap();
                    let read =
                        timeout(Duration::from_secs(20), conn.read(Vec::with_capacity(16))).await;
                    *o.borrow_mut() = match read {
                        Ok(BufResult(Ok(n), _)) => format!("read {n}"),
                        Ok(BufResult(Err(e), _)) => format!("{:?}", e.kind()),
                        Err(_) => "nothing".into(),
                    };
                }
            });
            sleep(Duration::from_millis(1)).await;
            let first = Rc::new(std::cell::Cell::new(true));
            let client = process::spawn_on(c, "client", move || {
                let first = first.clone();
                async move {
                    if !first.replace(false) {
                        return;
                    }
                    let mut conn = TcpStream::connect("server:80").await.unwrap();
                    sleep(Duration::from_millis(10)).await;
                    compio_sim::net::partition(
                        machine::current().unwrap(),
                        machine::by_name("server").unwrap(),
                    );
                    conn.write_all(b"request".to_vec()).await.0.unwrap();
                    std::future::pending::<()>().await;
                }
            });
            sleep(Duration::from_millis(100)).await;
            down(c, client);
            compio_sim::net::heal_all();
            sleep(Duration::from_secs(25)).await;
        })
        .unwrap();
    out.take()
}

/// A partition holds TCP data as the retransmissions its sender would make
/// once the link heals. A sender whose machine lost power retransmits
/// nothing, so what the partition held from it never arrives; a sender
/// whose process died leaves its socket to the kernel, which sends it.
#[test]
fn data_held_from_a_machine_that_lost_power_never_arrives() {
    assert_eq!(
        read_after_the_client_went_down(|m, _| machine::reboot(m)),
        "nothing"
    );
    assert_eq!(
        read_after_the_client_went_down(|m, _| machine::kill(m)),
        "nothing"
    );
    let killed = read_after_the_client_went_down(|_, p| process::kill(p));
    assert!(
        killed.starts_with("read "),
        "after a process kill: {killed}"
    );
}

/// The network draws made after B boots, when A's data waited for B to
/// boot and A then went down by `down`. With `held`, a partition held the
/// data first and the heal came while B was off. A rebooted B has no
/// socket for the data, so delivering it only draws an RST back to A: the
/// draw is what shows whether it was delivered.
fn net_draws_after_b_boots(down: fn(Machine, compio_sim::process::Process), held: bool) -> usize {
    use compio_sim::{Event, Stream};
    let mut sim = sim(0);
    sim.block_on(async move {
        let dc = machine::add_datacenter();
        let b = machine::add("b", dc);
        let a = machine::add("a", dc);
        process::spawn_on(b, "server", || async {
            let listener = TcpListener::bind("0.0.0.0:80").await.unwrap();
            let mut held = Vec::new();
            loop {
                held.push(listener.accept().await.unwrap().0);
            }
        });
        sleep(Duration::from_millis(1)).await;
        let first = std::rc::Rc::new(std::cell::Cell::new(true));
        let client = process::spawn_on(a, "client", move || {
            let first = first.clone();
            async move {
                if !first.replace(false) {
                    return;
                }
                let mut conn = TcpStream::connect("b:80").await.unwrap();
                sleep(Duration::from_millis(50)).await;
                conn.write_all(b"data".to_vec()).await.0.unwrap();
                std::future::pending::<()>().await;
            }
        });
        sleep(Duration::from_millis(20)).await;
        if held {
            compio_sim::net::partition(a, b);
            sleep(Duration::from_millis(80)).await;
            machine::kill(b);
            compio_sim::net::heal_all();
        } else {
            machine::kill(b);
            sleep(Duration::from_millis(80)).await;
        }
        down(a, client);
        // A marker in the trace, then B boots.
        let _ = compio_sim::rand::below(2);
        machine::reboot(b);
        sleep(Duration::from_secs(1)).await;
    })
    .unwrap();
    let trace = sim.trace();
    let events = trace.events();
    let marker = events
        .iter()
        .rposition(|e| {
            matches!(
                e,
                Event::Random {
                    stream: Stream::User,
                    ..
                }
            )
        })
        .expect("the marker");
    events[marker..]
        .iter()
        .filter(|e| {
            matches!(
                e,
                Event::Random {
                    stream: Stream::Net,
                    ..
                }
            )
        })
        .count()
}

/// Data waiting for a machine with no power to boot stands for the
/// retransmissions of its sender: if the sender's machine loses power
/// too, it never arrives, however it came to wait (sent while the machine
/// was off, or held by a partition that healed then). If only the
/// sender's process died, its kernel retransmits and the data arrives.
#[test]
fn data_waiting_for_a_machine_dies_with_its_sender_s_power() {
    for held in [false, true] {
        assert_eq!(
            net_draws_after_b_boots(|m, _| machine::kill(m), held),
            0,
            "held {held}"
        );
        assert!(
            net_draws_after_b_boots(|_, p| process::kill(p), held) > 0,
            "held {held}"
        );
    }
}
