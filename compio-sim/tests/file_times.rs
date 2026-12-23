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

/// The ages of `paths` on `machine`, by the machine's own clock.
async fn ages_on(machine: machine::Machine, paths: &'static [&'static str]) -> Vec<Duration> {
    let seen: Rc<RefCell<Vec<Duration>>> = Rc::default();
    let s = seen.clone();
    process::spawn_on(machine, "look", move || {
        let s = s.clone();
        async move {
            for p in paths {
                let m = compio::fs::metadata(p).await.unwrap().modified().unwrap();
                let age = SystemTime::now().duration_since(m).unwrap_or_default();
                s.borrow_mut().push(age);
            }
        }
    });
    compio::time::sleep(Duration::from_millis(100)).await;
    seen.borrow().clone()
}

#[test]
fn the_disk_owner_s_clock_stamps_every_change() {
    Builder::new()
        .seed(0)
        .build()
        .unwrap()
        .block_on(async {
            let dc = machine::add_datacenter();
            let m = machine::add("skewed", dc);
            time::set_clock_skew(m, 3_600_000_000_000);
            compio::time::sleep(Duration::from_secs(5)).await;
            // A fresh disk's own directories are as old as the disk: made
            // now, not in 1970.
            for age in ages_on(m, &["/", "/tmp", "/var", "/var/tmp"]).await {
                assert!(
                    age < Duration::from_millis(200),
                    "a fresh directory is {age:?} old"
                );
            }
            // The test driver changes the disk: the disk's machine's clock,
            // with its skew, stamps the change.
            compio::time::sleep(Duration::from_secs(5)).await;
            compio_sim::fs::Disk::from_machine(m)
                .create_dir_all("/made/by/driver")
                .unwrap();
            for age in ages_on(m, &["/made/by/driver"]).await {
                assert!(
                    age < Duration::from_millis(200),
                    "a directory the driver made is {age:?} old"
                );
            }
            // A write that lands late, on a slow disk, takes the time it lands.
            compio_sim::fs::Disk::from_machine(m)
                .set_faults(compio_sim::fs::DiskFaults::new().slow(1.0, Duration::from_millis(50)));
            let p = process::spawn_on(m, "w", || async {
                compio::fs::write("/slow", b"x".to_vec()).await.0.unwrap();
            });
            compio::time::sleep(Duration::from_millis(500)).await;
            let _ = p;
            for age in ages_on(m, &["/slow"]).await {
                assert!(
                    age < Duration::from_millis(1000),
                    "a slow write is {age:?} old"
                );
            }
            // A disk booted from an image: what it holds is stamped at the boot.
            let image = compio_sim::fs::Disk::from_machine(m).image();
            compio::time::sleep(Duration::from_secs(30)).await;
            compio_sim::fs::Disk::from_machine(m).boot(&image);
            for age in ages_on(m, &["/", "/slow"]).await {
                assert!(
                    age < Duration::from_millis(200),
                    "a booted file is {age:?} old"
                );
            }
        })
        .unwrap();
}
