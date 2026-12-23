//! A wake from another OS thread, made while the run loop ticks every
//! runtime, to a runtime it ticked earlier in that pass (#266). The run
//! loop must see it before it advances time or reports a deadlock.
#![cfg(all(compio_sim, target_os = "linux"))]

use std::cell::{Cell, RefCell};
use std::future::poll_fn;
use std::rc::Rc;
use std::task::{Poll, Waker};
use std::thread;
use std::time::Duration;

use compio::time::{Instant, sleep};
use compio_sim::{Builder, Escapes, machine, on_fresh_thread, process};

/// A flag one task sets and another waits on.
#[derive(Default)]
struct Flag {
    set: Cell<bool>,
    waiter: RefCell<Option<Waker>>,
}

impl Flag {
    /// Sets the flag and wakes its waiter from another OS thread, which has
    /// finished when this returns.
    fn set_from_thread(&self) {
        self.set.set(true);
        if let Some(waker) = self.waiter.borrow_mut().take() {
            thread::scope(|s| {
                s.spawn(move || waker.wake());
            });
        }
    }

    /// Sets the flag and wakes its waiter on this thread.
    fn set_here(&self) {
        self.set.set(true);
        if let Some(waker) = self.waiter.borrow_mut().take() {
            waker.wake();
        }
    }

    async fn wait(&self) {
        poll_fn(|cx| {
            if self.set.get() {
                Poll::Ready(())
            } else {
                *self.waiter.borrow_mut() = Some(cx.waker().clone());
                Poll::Pending
            }
        })
        .await;
    }
}

/// Process `a` boots first and waits for `b`, which waits for the test.
/// After a millisecond the test wakes `b` from another thread; `b`, run in
/// the pass that ticks every runtime, wakes `a` the same way, and `a` wakes
/// the test. Returns how long after the first wake `a` ran; with
/// `far_timer`, a task sleeps ten seconds meanwhile.
fn chained_foreign_wakes(far_timer: bool) -> Result<Duration, compio_sim::Error> {
    on_fresh_thread(move || {
        let mut sim = Builder::new()
            .seed(1)
            .escapes(Escapes::fail().allow("pthread_create"))
            .build()
            .unwrap();
        sim.block_on(async move {
            let (to_a, to_b, done) = (
                Rc::new(Flag::default()),
                Rc::new(Flag::default()),
                Rc::new(Flag::default()),
            );
            let ran = Rc::new(Cell::new(None::<Instant>));
            let dc = machine::add_datacenter();
            let m = machine::add("m", dc);
            process::spawn_on(m, "a", {
                let (to_a, done, ran) = (to_a.clone(), done.clone(), ran.clone());
                move || {
                    let (to_a, done, ran) = (to_a.clone(), done.clone(), ran.clone());
                    async move {
                        to_a.wait().await;
                        ran.set(Some(Instant::now()));
                        done.set_here();
                    }
                }
            });
            process::spawn_on(m, "b", {
                let (to_a, to_b) = (to_a.clone(), to_b.clone());
                move || {
                    let (to_a, to_b) = (to_a.clone(), to_b.clone());
                    async move {
                        to_b.wait().await;
                        to_a.set_from_thread();
                    }
                }
            });
            sleep(Duration::from_millis(1)).await;
            let woken = Instant::now();
            to_b.set_from_thread();
            if far_timer {
                compio::runtime::spawn(sleep(Duration::from_secs(10))).detach();
            }
            done.wait().await;
            ran.get().expect("`a` ran") - woken
        })
    })
}

#[test]
fn a_foreign_wake_in_the_tick_pass_is_no_deadlock() {
    // It was reported as `Deadlock { elapsed: 1ms }`.
    assert_eq!(chained_foreign_wakes(false).unwrap(), Duration::ZERO);
}

#[test]
fn a_foreign_wake_in_the_tick_pass_runs_at_once() {
    // The run loop jumped to the timer: `a` ran ten seconds late.
    assert_eq!(chained_foreign_wakes(true).unwrap(), Duration::ZERO);
}
