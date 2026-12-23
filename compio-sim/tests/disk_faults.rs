//! Random disk faults and the capacity limit, with `--cfg compio_sim`.
#![cfg(all(compio_sim, target_os = "linux"))]

use std::io::ErrorKind;
use std::time::Duration;

use compio::BufResult;
use compio::fs::{File, OpenOptions};
use compio::io::{AsyncReadAt, AsyncReadAtExt, AsyncWriteAt, AsyncWriteAtExt};
use compio_sim::Builder;
use compio_sim::fs::{Disk, DiskFaults};

fn run<T>(seed: u64, f: impl AsyncFnOnce(Disk) -> T) -> T {
    let mut sim = Builder::new().seed(seed).build().unwrap();
    sim.block_on(async {
        let disk = Disk::current();
        disk.create_dir_all("/data").unwrap();
        f(disk).await
    })
    .unwrap()
}

async fn open_rw(path: &str) -> File {
    OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .open(path)
        .await
        .unwrap()
}

async fn read(file: &File) -> std::io::Result<Vec<u8>> {
    let BufResult(res, buf) = file.read_to_end_at(Vec::new(), 0).await;
    res.map(|_| buf)
}

/// A durable file `/data/f` holding `old`.
async fn durable_file(disk: Disk) -> File {
    let mut file = open_rw("/data/f").await;
    file.write_all_at(b"old".to_vec(), 0).await.unwrap();
    file.sync_all().await.unwrap();
    File::open("/data").await.unwrap().sync_all().await.unwrap();
    assert_eq!(disk.snapshot().read("/data/f"), Some(&b"old"[..]));
    file
}

#[test]
fn a_failed_fsync_drops_the_dirty_pages() {
    run(0, async |disk| {
        let mut file = durable_file(disk).await;
        file.write_all_at(b"new".to_vec(), 0).await.unwrap();
        disk.set_faults(DiskFaults::new().fsync_failure(1.0));
        let err = file.sync_data().await.unwrap_err();
        assert_eq!(err.raw_os_error(), Some(libc::EIO));
        // The write is gone, and a retried sync succeeds with nothing to
        // make durable.
        assert_eq!(read(&file).await.unwrap(), b"old");
        disk.set_faults(DiskFaults::new());
        file.sync_all().await.unwrap();
        disk.power_loss();
        assert_eq!(read(&file).await.unwrap(), b"old");
    });
}

#[test]
fn writes_past_the_capacity_fail_with_enospc() {
    run(0, async |disk| {
        let mut file = open_rw("/data/f").await;
        disk.set_capacity(Some(disk.usage() + 10));
        file.write_all_at(vec![1; 8], 0).await.unwrap();
        // Overwriting needs no space.
        file.write_all_at(vec![2; 8], 0).await.unwrap();
        let err = file.write_all_at(vec![3; 8], 8).await.unwrap_err();
        assert_eq!(err.0.kind(), ErrorKind::StorageFull);
        assert_eq!(disk.usage(), 8);
        disk.set_capacity(None);
        file.write_all_at(vec![3; 8], 8).await.unwrap();
    });
}

#[test]
fn an_empty_write_past_a_full_disk_needs_no_space() {
    run(0, async |disk| {
        let mut file = open_rw("/data/f").await;
        disk.set_capacity(Some(disk.usage()));
        // It writes nothing, so it neither fails for space nor grows the file.
        let BufResult(res, _) = file.write_at(Vec::new(), 4096).await;
        assert_eq!(res.unwrap(), 0);
        assert_eq!(file.metadata().await.unwrap().len(), 0);
    });
}

#[test]
fn a_latent_error_lasts_until_the_range_is_rewritten() {
    run(0, async |disk| {
        let mut file = durable_file(disk).await;
        disk.latent_error("/data/f", 1, 1).unwrap();
        let err = read(&file).await.unwrap_err();
        assert_eq!(err.raw_os_error(), Some(libc::EIO));
        // Bytes outside the range still read.
        let BufResult(res, buf) = file.read_at(Vec::with_capacity(1), 0).await;
        assert_eq!((res.unwrap(), &buf[..]), (1, &b"o"[..]));
        file.write_all_at(b"L".to_vec(), 1).await.unwrap();
        assert_eq!(read(&file).await.unwrap(), b"oLd");

        // A random latent error stays after the faults are off.
        disk.set_faults(DiskFaults::new().read_error(1.0));
        assert!(read(&file).await.is_err());
        disk.set_faults(DiskFaults::new());
        assert!(read(&file).await.is_err());
        file.write_all_at(b"new".to_vec(), 0).await.unwrap();
        assert_eq!(read(&file).await.unwrap(), b"new");
        assert!(disk.latent_error("/data/missing", 0, 1).is_err());
    });
}

#[test]
fn a_bit_flip_corrupts_what_a_read_returns() {
    run(0, async |disk| {
        let file = durable_file(disk).await;
        disk.set_faults(DiskFaults::new().bit_flip(1.0));
        let flipped = read(&file).await.unwrap();
        let differing: u32 = flipped
            .iter()
            .zip(b"old")
            .map(|(a, b)| (a ^ b).count_ones())
            .sum();
        assert_eq!(differing, 1);
        disk.set_faults(DiskFaults::new());
        assert_eq!(read(&file).await.unwrap(), b"old");
    });
}

#[test]
fn a_slow_disk_takes_longer() {
    run(0, async |disk| {
        let mut file = open_rw("/data/f").await;
        let start = compio_sim::time::elapsed();
        for i in 0..20 {
            file.write_all_at(vec![i], u64::from(i)).await.unwrap();
        }
        let fast = compio_sim::time::elapsed() - start;
        disk.set_faults(DiskFaults::new().slow(1.0, Duration::from_secs(10)));
        let start = compio_sim::time::elapsed();
        for i in 0..20 {
            file.write_all_at(vec![i], u64::from(i)).await.unwrap();
        }
        let slow = compio_sim::time::elapsed() - start;
        assert!(fast < Duration::from_millis(20), "{fast:?}");
        assert!(slow > Duration::from_secs(20), "{slow:?}");
    });
}

#[test]
fn a_cancelled_write_may_still_land() {
    for (p, landed) in [(0.0, false), (1.0, true)] {
        run(0, async |disk| {
            let mut file = open_rw("/data/f").await;
            disk.set_faults(DiskFaults::new().cancelled_write_lands(p));
            let write = file.write_all_at(b"late".to_vec(), 0);
            let res = compio::time::timeout(Duration::from_nanos(1), write).await;
            assert!(res.is_err(), "the write finished first");
            compio::time::sleep(Duration::from_secs(1)).await;
            let data = read(&file).await.unwrap();
            assert_eq!(data == b"late", landed, "{data:?}");
        });
    }
}

#[test]
fn a_write_cancelled_by_a_kill_from_outside_lands_on_its_machine() {
    for (p, landed) in [(0.0, false), (1.0, true)] {
        let mut sim = Builder::new().build().unwrap();
        sim.block_on(async move {
            let dc = compio_sim::machine::add_datacenter();
            let m = compio_sim::machine::add("m", dc);
            let disk = Disk::from_machine(m);
            disk.set_faults(
                DiskFaults::new()
                    .cancelled_write_lands(p)
                    .slow(1.0, Duration::from_secs(10)),
            );
            let server = compio_sim::process::spawn_on(m, "writer", || async {
                let mut file = open_rw("/tmp/f").await;
                file.write_all_at(b"late".to_vec(), 0).await.unwrap();
                unreachable!("killed before the slow write completes");
            });
            // Let the process start its write, then kill it from here.
            compio::time::sleep(Duration::from_millis(1)).await;
            while disk
                .trace("/tmp/f")
                .iter()
                .all(|e| e.kind != compio_sim::fs::DiskOp::Write)
            {
                compio::time::sleep(Duration::from_micros(10)).await;
            }
            compio_sim::process::kill(server);
            // The process's driver hands the cancel to the world at its next poll.
            compio::time::sleep(Duration::from_millis(1)).await;
            let writes: Vec<_> = disk
                .trace("/tmp/f")
                .into_iter()
                .filter(|e| e.kind == compio_sim::fs::DiskOp::Write)
                .collect();
            assert_eq!(writes.len(), 1);
            let expected = if landed { Ok(4) } else { Err(libc::ECANCELED) };
            assert_eq!(writes[0].result, Some(expected));
        })
        .unwrap();
    }
}

#[test]
fn land_cancelled_at_lands_exactly_the_chosen_write() {
    use compio_sim::fs::{DiskOp, OpFilter};

    run(0, async |disk| {
        let mut file = open_rw("/data/f").await;
        let writes = OpFilter::any().kinds([DiskOp::Write]);
        disk.land_cancelled_at(2, writes.clone());
        for (i, data) in [b"aaa", b"bbb", b"ccc"].into_iter().enumerate() {
            let write = file.write_all_at(data.to_vec(), 3 * i as u64);
            let res = compio::time::timeout(Duration::from_nanos(1), write).await;
            assert!(res.is_err(), "the write finished first");
        }
        compio::time::sleep(Duration::from_secs(1)).await;
        assert_eq!(read(&file).await.unwrap(), b"\0\0\0bbb");
        let results: Vec<_> = disk
            .trace("/data/f")
            .into_iter()
            .filter(|e| e.kind == DiskOp::Write)
            .map(|e| e.result)
            .collect();
        assert_eq!(
            results,
            [
                Some(Err(libc::ECANCELED)),
                Some(Ok(3)),
                Some(Err(libc::ECANCELED))
            ]
        );

        // A chosen write that is not cancelled simply completes; stop_failing
        // forgets a choice not reached yet.
        disk.land_cancelled_at(1, writes.clone());
        file.write_all_at(b"x".to_vec(), 0).await.unwrap();
        disk.land_cancelled_at(1, writes);
        disk.stop_failing();
        let write = file.write_all_at(b"y".to_vec(), 0);
        assert!(
            compio::time::timeout(Duration::from_nanos(1), write)
                .await
                .is_err()
        );
        compio::time::sleep(Duration::from_secs(1)).await;
        assert_eq!(read(&file).await.unwrap(), b"x\0\0bbb");
    });
}

#[test]
fn a_write_cancelled_after_a_crash_does_not_land() {
    use compio_sim::fs::{CrashPoint, DiskOp, OpFilter};

    run(0, async |disk| {
        let mut file = durable_file(disk).await;
        disk.land_cancelled_at(1, OpFilter::any().under("/data/f").kinds([DiskOp::Write]));
        disk.crash_at(1, CrashPoint::Before, OpFilter::any().under("/data/g"));
        {
            let mut write = Box::pin(file.write_all_at(b"new".to_vec(), 0));
            let started = compio::time::timeout(Duration::from_nanos(1), write.as_mut()).await;
            assert!(started.is_err(), "the write finished first");
            // Another op loses power while the write is in flight.
            let err = open_rw_result("/data/g").await.unwrap_err();
            assert_eq!(err.raw_os_error(), Some(libc::EIO));
            assert!(disk.is_crashed());
            // The write is cancelled only after the power is gone.
        }
        disk.restart();
        let file = File::open("/data/f").await.unwrap();
        assert_eq!(read(&file).await.unwrap(), b"old");
    });
}

async fn open_rw_result(path: &str) -> std::io::Result<File> {
    OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .open(path)
        .await
}

#[test]
fn a_latent_error_takes_any_range() {
    run(0, async |disk| {
        let file = durable_file(disk).await;
        // A range past the end leaves the data readable.
        disk.latent_error("/data/f", u64::MAX, 2).unwrap();
        disk.latent_error("/data/f", u64::MAX - 1, u64::MAX)
            .unwrap();
        assert_eq!(read(&file).await.unwrap(), b"old");
        // A range to the largest offset covers the whole file.
        disk.latent_error("/data/f", 0, u64::MAX).unwrap();
        let err = read(&file).await.unwrap_err();
        assert_eq!(err.raw_os_error(), Some(libc::EIO));
    });
}

#[test]
fn a_cancelled_write_that_lands_still_needs_space() {
    use compio_sim::fs::{DiskOp, OpFilter};

    run(0, async |disk| {
        let mut file = open_rw("/data/f").await;
        file.write_all_at(vec![1; 8], 0).await.unwrap();
        disk.set_capacity(Some(disk.usage() + 4));
        disk.land_cancelled_at(1, OpFilter::any().kinds([DiskOp::Write]));
        let write = file.write_all_at(vec![2; 8], 8);
        let res = compio::time::timeout(Duration::from_nanos(1), write).await;
        assert!(res.is_err(), "the write finished first");
        compio::time::sleep(Duration::from_secs(1)).await;
        // As a write that ran, it fails for space and changes nothing.
        assert_eq!(disk.usage(), 8);
        assert_eq!(read(&file).await.unwrap(), [1; 8]);
        let writes: Vec<_> = disk
            .trace("/data/f")
            .into_iter()
            .filter(|e| e.kind == DiskOp::Write)
            .map(|e| e.result)
            .collect();
        assert_eq!(writes, [Some(Ok(8)), Some(Err(libc::ENOSPC))]);
    });
}

#[test]
fn an_op_in_flight_when_power_is_lost_fails_after_the_restart() {
    use compio_sim::fs::{CrashPoint, DiskOp, OpFilter};

    run(0, async |disk| {
        drop(durable_file(disk).await);
        disk.crash_at(1, CrashPoint::Before, OpFilter::any().under("/data/g"));
        let rename = compio::runtime::spawn(compio::fs::rename("/data/f", "/data/h"));
        compio::time::sleep(Duration::from_nanos(1)).await;
        let err = open_rw_result("/data/g").await.unwrap_err();
        assert_eq!(err.raw_os_error(), Some(libc::EIO));
        disk.restart();
        // The rename was cut by the power loss: it fails, and doesn't run
        // on the restarted disk.
        let err = rename.await.unwrap().unwrap_err();
        assert_eq!(err.raw_os_error(), Some(libc::EIO));
        assert!(compio::fs::metadata("/data/f").await.is_ok());
        let renames: Vec<_> = disk
            .trace("/data/f")
            .into_iter()
            .filter(|e| e.kind == DiskOp::Rename)
            .map(|e| e.result)
            .collect();
        assert_eq!(renames, [Some(Err(libc::EIO))]);
    });
}

/// A write that `crash_at(.., After)` chose and that is cancelled before it
/// completes still ends, so power is lost then: after its bytes, when it
/// lands, or with nothing written, when it does not.
#[test]
fn a_crash_after_a_cancelled_write_still_loses_power() {
    use compio_sim::fs::{CrashPoint, DiskOp, OpFilter};

    for land in [true, false] {
        run(0, async |disk| {
            let mut file = durable_file(disk).await;
            let writes = OpFilter::any().under("/data/f").kinds([DiskOp::Write]);
            if land {
                disk.land_cancelled_at(1, writes.clone());
            }
            disk.crash_at(1, CrashPoint::After, writes);
            let write = file.write_all_at(b"new".to_vec(), 0);
            let res = compio::time::timeout(Duration::from_nanos(1), write).await;
            assert!(res.is_err(), "the write finished first");
            compio::time::sleep(Duration::from_millis(1)).await;
            assert!(disk.is_crashed(), "land {land}: no power loss");
            let last = disk.trace("/data/f").last().map(|e| e.result);
            let expected = if land { Ok(3) } else { Err(libc::ECANCELED) };
            assert_eq!(last, Some(Some(expected)));
        });
    }
}

/// When a `fail_at` and a `crash_at(.., After)` choose the same operation,
/// it fails with the errno, without effect, and then power is lost.
#[test]
fn a_crash_after_a_failed_op_still_loses_power() {
    use compio_sim::fs::{CrashPoint, DiskOp, OpFilter};

    run(0, async |disk| {
        let mut file = durable_file(disk).await;
        let writes = OpFilter::any().under("/data/f").kinds([DiskOp::Write]);
        disk.fail_at(1, libc::ENOSPC, writes.clone());
        disk.crash_at(1, CrashPoint::After, writes);
        let err = file.write_all_at(b"new".to_vec(), 0).await.0.unwrap_err();
        assert_eq!(err.raw_os_error(), Some(libc::ENOSPC));
        assert!(disk.is_crashed());
        disk.restart();
        assert_eq!(disk.snapshot().read("/data/f"), Some(&b"old"[..]));
    });
}

/// A write still in flight when its machine powers off never lands: the
/// power is cut before the process's ops are cancelled, so after the
/// reboot the file holds only what was durable.
#[test]
fn a_write_in_flight_when_its_machine_powers_off_never_lands() {
    use compio_sim::fs::{DiskOp, OpFilter};
    use compio_sim::{machine, process};

    let mut sim = Builder::new().seed(0).build().unwrap();
    sim.block_on(async {
        let m = machine::add("m", machine::add_datacenter());
        let disk = Disk::from_machine(m);
        disk.create_dir_all("/data").unwrap();
        process::spawn_on(m, "writer", || async {
            let mut file = durable_file(Disk::current()).await;
            file.write_all_at(b"new".to_vec(), 0).await.unwrap();
        });
        let writes = OpFilter::any().under("/data/f").kinds([DiskOp::Write]);
        // The second write, "new", lands although cancelled.
        disk.land_cancelled_at(2, writes);
        let in_flight = || {
            disk.trace("/data/f")
                .iter()
                .filter(|e| e.kind == DiskOp::Write)
                .nth(1)
                .is_some_and(|e| e.result.is_none())
        };
        while !in_flight() {
            compio::time::sleep(Duration::from_micros(1)).await;
        }
        machine::kill(m);
        compio::time::sleep(Duration::from_millis(100)).await;
        machine::reboot(m);
        assert_eq!(disk.image().read("/data/f"), Some(&b"old"[..]));
    })
    .unwrap();
}
