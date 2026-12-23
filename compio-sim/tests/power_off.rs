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
