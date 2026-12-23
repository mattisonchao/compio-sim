//! `umask` inside a simulation, with `--cfg compio_sim`: each simulated
//! process has its own mask, 022 when it starts, which the simulated disk
//! applies to what the process creates; the real process's mask is left
//! alone.
#![cfg(all(compio_sim, target_os = "linux"))]
// `umask` has no safe wrapper in std.
#![allow(unsafe_code)]

use std::cell::RefCell;
use std::os::unix::fs::PermissionsExt;
use std::rc::Rc;
use std::time::Duration;

use compio_sim::{Builder, machine, process};

/// What each run of a process saw: its tag, the mask `umask` returned, and
/// the modes of the file, directory and socket name it made.
type Seen = Rc<RefCell<Vec<(String, u32, [u32; 3])>>>;

fn set_umask(mask: libc::mode_t) -> libc::mode_t {
    // SAFETY: umask takes any mask and cannot fail.
    unsafe { libc::umask(mask) }
}

async fn mode(path: &str) -> u32 {
    compio::fs::metadata(path)
        .await
        .unwrap()
        .permissions()
        .mode()
        & 0o777
}

/// Creates a file, a directory and a Unix socket name under `dir` and
/// returns their modes.
async fn create(dir: &str) -> [u32; 3] {
    compio::fs::create_dir(dir).await.unwrap();
    compio::fs::write(format!("{dir}/file"), b"x".to_vec())
        .await
        .0
        .unwrap();
    compio::fs::create_dir(format!("{dir}/sub")).await.unwrap();
    let _l = compio::net::UnixListener::bind(format!("{dir}/sock"))
        .await
        .unwrap();
    [
        mode(&format!("{dir}/file")).await,
        mode(&format!("{dir}/sub")).await,
        mode(&format!("{dir}/sock")).await,
    ]
}

#[test]
fn each_process_has_its_own_umask() {
    // Outside any simulation: the real mask, which the simulation leaves alone.
    let real = set_umask(0o022);
    set_umask(real);
    let seen: Seen = Rc::default();
    let s = seen.clone();
    Builder::new()
        .seed(0)
        .build()
        .unwrap()
        .block_on(async move {
            let m = machine::add("m", machine::add_datacenter());
            let s1 = s.clone();
            let private = process::spawn_on(m, "private", move || {
                let s = s1.clone();
                async move {
                    let old = set_umask(0o077);
                    let tag = format!("private{}", s.borrow().len());
                    let modes = create(&format!("/{tag}")).await;
                    s.borrow_mut().push((tag, old, modes));
                }
            });
            compio::time::sleep(Duration::from_millis(10)).await;
            let s2 = s.clone();
            process::spawn_on(m, "plain", move || {
                let s = s2.clone();
                async move {
                    let old = set_umask(0o022);
                    let modes = create("/plain").await;
                    s.borrow_mut().push(("plain".to_string(), old, modes));
                }
            });
            compio::time::sleep(Duration::from_millis(10)).await;
            // A new incarnation starts with 022 again.
            process::restart(private);
            compio::time::sleep(Duration::from_millis(10)).await;
        })
        .unwrap();
    assert_eq!(set_umask(real), real, "the real mask was changed");
    let seen = seen.borrow();
    assert_eq!(
        seen[0],
        ("private0".to_string(), 0o022, [0o600, 0o700, 0o700])
    );
    assert_eq!(seen[1], ("plain".to_string(), 0o022, [0o644, 0o755, 0o755]));
    // Restarted: its umask call found 022, not the 077 it set before.
    assert_eq!(
        seen[2],
        ("private2".to_string(), 0o022, [0o600, 0o700, 0o700])
    );
}
