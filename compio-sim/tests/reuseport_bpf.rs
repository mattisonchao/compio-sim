//! Classic BPF programs on `SO_REUSEPORT` groups (`SO_ATTACH_REUSEPORT_CBPF`),
//! with `--cfg compio_sim`.
#![cfg(all(compio_sim, target_os = "linux"))]
#![allow(unsafe_code)]

use std::cell::RefCell;
use std::io;
use std::os::fd::AsRawFd;
use std::rc::Rc;
use std::time::Duration;

use compio::net::{TcpListener, TcpSocket, TcpStream};
use compio_sim::Builder;

const LD_W_LEN: u16 = 0x80;
const LD_B_ABS: u16 = 0x30;
const RET_K: u16 = 0x06;
const RET_A: u16 = 0x16;
const ALU_ADD_K: u16 = 0x04;

fn insn(code: u16, k: u32) -> libc::sock_filter {
    libc::sock_filter {
        code,
        jt: 0,
        jf: 0,
        k,
    }
}

/// Attaches `program` to the group of `fd` through libc, as code that
/// steers a group does.
fn attach(fd: &impl AsRawFd, program: &[libc::sock_filter]) -> io::Result<()> {
    let mut program = program.to_vec();
    let fprog = libc::sock_fprog {
        len: u16::try_from(program.len()).unwrap(),
        filter: program.as_mut_ptr(),
    };
    // SAFETY: `fprog` points at `program`, which outlives the call.
    let result = unsafe {
        libc::setsockopt(
            fd.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_ATTACH_REUSEPORT_CBPF,
            std::ptr::from_ref(&fprog).cast(),
            size_of::<libc::sock_fprog>() as libc::socklen_t,
        )
    };
    if result == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

fn detach(fd: &impl AsRawFd) -> io::Result<()> {
    let zero: libc::c_int = 0;
    // SAFETY: the value is one int.
    let result = unsafe {
        libc::setsockopt(
            fd.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_DETACH_REUSEPORT_BPF,
            std::ptr::from_ref(&zero).cast(),
            size_of::<libc::c_int>() as libc::socklen_t,
        )
    };
    if result == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

fn run(f: impl AsyncFnOnce()) {
    Builder::new()
        .seed(7)
        .build()
        .unwrap()
        .block_on(async { f().await })
        .unwrap();
}

/// `n` listeners on 127.0.0.1:80 in one group, in bind order.
async fn group(n: usize) -> Vec<TcpListener> {
    let mut listeners = Vec::new();
    for _ in 0..n {
        let socket = TcpSocket::new_v4().await.unwrap();
        socket.set_reuseport(true).unwrap();
        socket.bind("127.0.0.1:80".parse().unwrap()).await.unwrap();
        listeners.push(socket.listen(16).await.unwrap());
    }
    listeners
}

/// Accepts on every listener, and returns the log of which one took each
/// connection.
fn accept_all(listeners: Vec<TcpListener>) -> Rc<RefCell<Vec<usize>>> {
    let log = Rc::new(RefCell::new(Vec::new()));
    for (i, listener) in listeners.into_iter().enumerate() {
        let log = log.clone();
        compio::runtime::spawn(async move {
            loop {
                let Ok((conn, _)) = listener.accept().await else {
                    return;
                };
                log.borrow_mut().push(i);
                drop(conn);
            }
        })
        .detach();
    }
    log
}

/// Opens `n` connections and lets them be accepted.
async fn connect(n: usize) {
    for _ in 0..n {
        TcpStream::connect("127.0.0.1:80").await.unwrap();
    }
    compio::time::sleep(Duration::from_millis(100)).await;
}

#[test]
fn a_program_picks_the_listener_of_each_connection() {
    run(async || {
        let listeners = group(3).await;
        attach(&listeners[0], &[insn(RET_K, 2)]).unwrap();
        let log = accept_all(listeners);
        connect(10).await;
        assert_eq!(*log.borrow(), vec![2; 10]);
    });
}

#[test]
fn a_program_sees_the_syn_s_empty_payload() {
    run(async || {
        let listeners = group(3).await;
        // Its length is 0, and a load from it ends the program with 0.
        attach(
            &listeners[2],
            &[insn(LD_W_LEN, 0), insn(ALU_ADD_K, 1), insn(RET_A, 0)],
        )
        .unwrap();
        let log = accept_all(listeners);
        connect(5).await;
        assert_eq!(*log.borrow(), vec![1; 5]);
    });
    run(async || {
        let listeners = group(3).await;
        attach(&listeners[1], &[insn(LD_B_ABS, 0), insn(RET_K, 2)]).unwrap();
        let log = accept_all(listeners);
        connect(5).await;
        assert_eq!(*log.borrow(), vec![0; 5]);
    });
}

#[test]
fn an_index_past_the_group_falls_back_to_spreading() {
    run(async || {
        let listeners = group(3).await;
        attach(&listeners[0], &[insn(RET_K, u32::MAX)]).unwrap();
        let log = accept_all(listeners);
        connect(30).await;
        let log = log.borrow();
        assert_eq!(log.len(), 30);
        for i in 0..3 {
            assert!(log.contains(&i), "listener {i} took none: {log:?}");
        }
    });
}

#[test]
fn the_last_listener_takes_the_place_of_one_that_leaves() {
    run(async || {
        let mut listeners = group(4).await;
        attach(&listeners[0], &[insn(RET_K, 1)]).unwrap();
        // Listener 1 leaves; listener 3 becomes index 1.
        drop(listeners.remove(1));
        compio::time::sleep(Duration::from_millis(1)).await;
        let log = accept_all(listeners);
        connect(4).await;
        // `accept_all` numbers the rest 0, 1, 2: the old listener 3 is 2.
        assert_eq!(*log.borrow(), vec![2; 4]);
    });
}

#[test]
fn the_program_stays_when_the_first_listener_leaves_and_can_be_detached() {
    run(async || {
        let mut listeners = group(3).await;
        attach(&listeners[2], &[insn(RET_K, 0)]).unwrap();
        // The first leaves: the last takes index 0, and keeps the program.
        drop(listeners.remove(0));
        compio::time::sleep(Duration::from_millis(1)).await;
        detach(&listeners[0]).unwrap();
        let err = detach(&listeners[1]).unwrap_err();
        assert_eq!(err.raw_os_error(), Some(libc::ENOENT));
        attach(&listeners[0], &[insn(RET_K, 0)]).unwrap();
        let log = accept_all(listeners);
        connect(3).await;
        // Index 0 is the old last listener, numbered 1 here.
        assert_eq!(*log.borrow(), vec![1; 3]);
    });
}

#[test]
fn a_program_linux_refuses_fails_with_einval() {
    run(async || {
        let listeners = group(1).await;
        for bad in [
            vec![],
            vec![insn(LD_W_LEN, 0)],
            vec![insn(LD_B_ABS, 0xffff_f000), insn(RET_K, 0)],
        ] {
            let err = attach(&listeners[0], &bad).unwrap_err();
            assert_eq!(err.raw_os_error(), Some(libc::EINVAL), "{}", bad.len());
        }
    });
}
