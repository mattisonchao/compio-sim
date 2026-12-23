//! Every simulated machine has a host name of its own, with
//! `--cfg compio_sim`: its name, as `gethostname` and `uname` report it in
//! its processes, and `localhost` for the code outside any process.
#![cfg(all(compio_sim, target_os = "linux"))]
#![allow(unsafe_code)]

use std::cell::RefCell;
use std::rc::Rc;
use std::time::Duration;

use compio_sim::{Builder, machine, process};

/// What `gethostname` and `uname` say here.
fn names() -> (String, String) {
    let mut buf = [0u8; 256];
    // SAFETY: the buffer has 256 writable bytes.
    let r = unsafe { libc::gethostname(buf.as_mut_ptr().cast(), buf.len()) };
    assert_eq!(r, 0);
    let host = std::ffi::CStr::from_bytes_until_nul(&buf)
        .unwrap()
        .to_string_lossy()
        .into_owned();
    // SAFETY: a zeroed utsname is valid, and uname fills it.
    let mut u: libc::utsname = unsafe { std::mem::zeroed() };
    // SAFETY: `u` is a valid utsname for uname to fill.
    assert_eq!(unsafe { libc::uname(&mut u) }, 0);
    // SAFETY: uname wrote a NUL-terminated node name.
    let node = unsafe { std::ffi::CStr::from_ptr(u.nodename.as_ptr()) }
        .to_bytes()
        .to_vec();
    (host, String::from_utf8(node).unwrap())
}

#[test]
fn each_machine_has_its_own_host_name() {
    Builder::new()
        .seed(0)
        .build()
        .unwrap()
        .block_on(async {
            let dc = machine::add_datacenter();
            let seen: Rc<RefCell<Vec<(String, String)>>> = Rc::default();
            for name in ["alpha", "beta"] {
                let m = machine::add(name, dc);
                let seen = seen.clone();
                process::spawn_on(m, "p", move || {
                    let seen = seen.clone();
                    async move { seen.borrow_mut().push(names()) }
                });
            }
            compio::time::sleep(Duration::from_millis(1)).await;
            let mut seen = seen.borrow().clone();
            seen.sort();
            assert_eq!(
                seen,
                [
                    ("alpha".to_owned(), "alpha".to_owned()),
                    ("beta".to_owned(), "beta".to_owned())
                ]
            );
            assert_eq!(names(), ("localhost".to_owned(), "localhost".to_owned()));
        })
        .unwrap();
}

#[test]
fn a_machine_name_ending_in_a_dot_is_the_same_name() {
    Builder::new()
        .seed(0)
        .build()
        .unwrap()
        .block_on(async {
            let m = machine::add("srv", machine::add_datacenter());
            process::spawn_on(m, "server", || async {
                let l = compio::net::TcpListener::bind("0.0.0.0:80").await.unwrap();
                loop {
                    let _ = l.accept().await;
                }
            });
            compio::time::sleep(Duration::from_millis(2)).await;
            for name in ["srv:80", "srv.:80", "SRV.:80"] {
                compio::net::TcpStream::connect(name).await.unwrap();
            }
        })
        .unwrap();
}
