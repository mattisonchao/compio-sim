//! File times follow the machine's wall clock, with `--cfg compio_sim`: the
//! simulation's wall-clock start, the virtual time since, and the
//! machine's clock skew, as Linux stamps a file from its machine's clock.
#![cfg(all(compio_sim, target_os = "linux"))]
#![allow(
    clippy::disallowed_methods,
    reason = "the wall clock is what a file's age is measured against"
)]

use std::cell::RefCell;
use std::rc::Rc;
use std::time::{Duration, SystemTime};

use compio_sim::{Builder, machine, process, time};

#[test]
fn a_file_takes_its_machines_wall_clock() {
    Builder::new()
        .seed(0)
        .build()
        .unwrap()
        .block_on(async {
            let dc = machine::add_datacenter();
            let skewed = machine::add("skewed", dc);
            time::set_clock_skew(skewed, 3_600_000_000_000);
            compio::time::sleep(Duration::from_secs(5)).await;
            let seen: Rc<RefCell<Vec<(Duration, SystemTime)>>> = Rc::default();
            let s = seen.clone();
            process::spawn_on(skewed, "p", move || {
                let s = s.clone();
                async move {
                    compio::fs::write("/f", b"x".to_vec()).await.0.unwrap();
                    let m = compio::fs::metadata("/f")
                        .await
                        .unwrap()
                        .modified()
                        .unwrap();
                    let now = SystemTime::now();
                    s.borrow_mut()
                        .push((now.duration_since(m).unwrap_or_default(), m));
                }
            });
            compio::time::sleep(Duration::from_millis(100)).await;
            let (age, modified) = seen.borrow()[0];
            // As old as the write, by the machine's own clock.
            assert!(age < Duration::from_millis(100), "age {age:?}");
            // An hour ahead of the clock outside any machine.
            let ahead = modified.duration_since(SystemTime::now()).unwrap();
            assert!(ahead > Duration::from_secs(3500), "{ahead:?} ahead");
        })
        .unwrap();
}
