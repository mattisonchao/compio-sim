//! A child forked from a simulation, which closes its fds with
//! `close_range` or `closefrom` before it execs or exits, as a `pre_exec`
//! hook or a C library that spawns a helper does. The fork copies only the
//! forking thread: a lock another thread held at that moment stays held in
//! the child forever, so the close hooks must take none there.
#![cfg(all(compio_sim, target_os = "linux"))]
#![allow(unsafe_code)]

use std::net::Ipv4Addr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::thread;

use compio::net::TcpListener;
use compio_sim::{Builder, Escapes, on_fresh_thread};
use libc::{c_int, pid_t};

unsafe extern "C" {
    // Not in the `libc` crate.
    fn closefrom(low: c_int);
}

/// How many children to fork: enough that some fork lands while another
/// thread holds a lock the hooks would take.
const CHILDREN: usize = 200;

/// How many threads read real fds while the simulation forks: each read
/// looks its fd up in the record of fds made inside a simulation.
const CHURN: usize = 2;

/// Forks [`CHILDREN`] children from inside a simulation that made a real
/// fd, while `churn` threads close real fds. Each child closes every fd from
/// 3 up and exits. Returns their pids.
fn fork_children() -> Vec<pid_t> {
    on_fresh_thread(|| {
        let mut builder = Builder::new();
        builder.seed(1).escapes(Escapes::fail().allow("open"));
        let mut sim = builder.build().unwrap();
        sim.block_on(async {
            // A real file made inside the simulation: from now on every
            // close, on any thread, looks it up in the record of such fds.
            // SAFETY: opens a file with a C string path.
            let file = unsafe { libc::open64(c"/dev/null".as_ptr(), libc::O_RDONLY) };
            assert!(file > 2, "open failed");
            // A placeholder, for the child to find among its fds.
            let listener = TcpListener::bind((Ipv4Addr::UNSPECIFIED, 80))
                .await
                .unwrap();
            let mut children = Vec::with_capacity(CHILDREN);
            for i in 0..CHILDREN {
                // SAFETY: the child calls only the close hooks and `_exit`.
                let pid = unsafe { libc::fork() };
                assert!(pid >= 0, "fork failed");
                if pid == 0 {
                    // SAFETY: closes every fd of the child from 3 up, then
                    // ends it without running anything else.
                    unsafe {
                        if i % 2 == 0 {
                            libc::close_range(3, c_int::MAX as u32, 0);
                        } else {
                            closefrom(3);
                        }
                        libc::_exit(0);
                    }
                }
                children.push(pid);
            }
            drop(listener);
            // SAFETY: closes the file opened above.
            unsafe { libc::close(file) };
            children
        })
        .unwrap()
    })
}

/// Waits for `children` to exit, for up to two seconds in all; kills and
/// returns those that did not.
#[allow(
    clippy::disallowed_methods,
    reason = "waits for real processes, outside any simulation"
)]
fn stuck(children: Vec<pid_t>) -> Vec<pid_t> {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    let mut left = children;
    while !left.is_empty() && std::time::Instant::now() < deadline {
        left.retain(|&pid| {
            let mut status = 0;
            // SAFETY: reaps one child of this process without waiting.
            let res = unsafe { libc::waitpid(pid, &raw mut status, libc::WNOHANG) };
            if res == pid {
                assert!(
                    libc::WIFEXITED(status) && libc::WEXITSTATUS(status) == 0,
                    "child {pid} ended with status {status:#x}"
                );
            }
            res == 0
        });
        thread::sleep(std::time::Duration::from_millis(5));
    }
    for &pid in &left {
        // SAFETY: kills and reaps a child of this process.
        unsafe {
            libc::kill(pid, libc::SIGKILL);
            libc::waitpid(pid, std::ptr::null_mut(), 0);
        }
    }
    left
}

#[test]
#[allow(
    clippy::disallowed_methods,
    reason = "real threads keep closing real fds while the simulation forks"
)]
fn a_forked_child_closes_its_fds_without_waiting_on_a_lock() {
    let stop = Arc::new(AtomicBool::new(false));
    let running = Arc::new(AtomicUsize::new(0));
    let churn: Vec<_> = (0..CHURN)
        .map(|_| {
            let stop = stop.clone();
            let running = running.clone();
            thread::spawn(move || {
                // SAFETY: opens a file of this thread's own.
                let fd = unsafe { libc::open64(c"/dev/null".as_ptr(), libc::O_RDONLY) };
                assert!(fd > 2, "open failed");
                running.fetch_add(1, Ordering::Release);
                let mut byte = 0u8;
                while !stop.load(Ordering::Relaxed) {
                    // SAFETY: reads at most one byte into `byte`.
                    unsafe { libc::read(fd, (&raw mut byte).cast(), 1) };
                }
                // SAFETY: closes the file opened above.
                unsafe { libc::close(fd) };
            })
        })
        .collect();
    while running.load(Ordering::Acquire) < CHURN {
        thread::yield_now();
    }
    let children = fork_children();
    stop.store(true, Ordering::Relaxed);
    for thread in churn {
        thread.join().unwrap();
    }
    let stuck = stuck(children);
    assert!(
        stuck.is_empty(),
        "{} of {CHILDREN} forked children hung closing their fds",
        stuck.len()
    );
}
