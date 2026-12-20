//! Each subsystem draws from its own random stream.

use std::cell::RefCell;
use std::future::poll_fn;
use std::rc::Rc;
use std::task::Poll;

use compio_sim::{Builder, Event, Stream};

async fn yield_now() {
    let mut yielded = false;
    poll_fn(|cx| {
        if yielded {
            Poll::Ready(())
        } else {
            yielded = true;
            cx.waker().wake_by_ref();
            Poll::Pending
        }
    })
    .await
}

/// The order in which three tasks take their steps, after `extra` user draws.
fn order(seed: u64, extra: usize) -> (Vec<u32>, compio_sim::Trace) {
    let mut sim = Builder::new().seed(seed).build().unwrap();
    let order = sim
        .block_on(async move {
            for _ in 0..extra {
                let _ = compio_sim::rand::u64();
            }
            let order = Rc::new(RefCell::new(Vec::new()));
            let tasks: Vec<_> = (0..3)
                .map(|t| {
                    let order = order.clone();
                    compio::runtime::spawn(async move {
                        for _ in 0..3 {
                            order.borrow_mut().push(t);
                            yield_now().await;
                        }
                    })
                })
                .collect();
            for task in tasks {
                task.await.unwrap();
            }
            order.take()
        })
        .unwrap();
    (order, sim.trace())
}

#[test]
fn user_draws_do_not_shift_the_task_order() {
    for seed in 0..8 {
        let (plain, trace) = order(seed, 0);
        let (shifted, _) = order(seed, 5);
        assert_eq!(plain, shifted, "seed {seed}");
        assert!(trace.events().iter().any(|e| matches!(
            e,
            Event::Random {
                stream: Stream::Sched,
                ..
            }
        )));
    }
}

#[cfg(all(compio_sim, target_os = "linux"))]
#[test]
fn user_draws_do_not_shift_network_latency() {
    use compio::io::{AsyncReadExt, AsyncWriteExt};
    use compio::net::{TcpListener, TcpStream};

    let elapsed = |seed: u64, extra: usize| {
        let mut sim = Builder::new().seed(seed).build().unwrap();
        sim.block_on(async move {
            let listener = TcpListener::bind("127.0.0.1:9").await.unwrap();
            let server = compio::runtime::spawn(async move {
                let (mut conn, _) = listener.accept().await.unwrap();
                conn.write_all(b"pong".to_vec()).await.unwrap();
            });
            for _ in 0..extra {
                let _ = compio_sim::rand::u64();
            }
            let mut client = TcpStream::connect("127.0.0.1:9").await.unwrap();
            let (_, reply) = client.read_exact(Vec::with_capacity(4)).await.unwrap();
            assert_eq!(reply, b"pong");
            server.await.unwrap();
            compio_sim::time::elapsed()
        })
        .unwrap()
    };
    for seed in 0..8 {
        let plain: std::time::Duration = elapsed(seed, 0);
        assert_eq!(plain, elapsed(seed, 7), "seed {seed}");
    }
}
