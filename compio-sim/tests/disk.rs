//! The disk model, with `--cfg compio_sim`.
#![cfg(all(compio_sim, target_os = "linux"))]

use std::collections::BTreeSet;
use std::io::ErrorKind;
use std::os::unix::fs::PermissionsExt;
use std::time::Duration;

use compio::BufResult;
use compio::fs::{File, OpenOptions, Permissions};
use compio::io::{AsyncReadAtExt, AsyncWriteAt, AsyncWriteAtExt};
use compio_sim::Builder;
use compio_sim::fs::{CrashPoint, Disk, DiskImage, DiskOp, ImageEntry, OpFilter, RenameOrdering};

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

async fn sync_dir(path: &str) {
    File::open(path).await.unwrap().sync_all().await.unwrap();
}

async fn read(path: &str) -> Vec<u8> {
    let file = File::open(path).await.unwrap();
    file.read_to_end_at(Vec::new(), 0).await.unwrap().1
}

#[test]
fn a_new_name_is_durable_after_its_directory_sync() {
    run(1, async |disk| {
        let mut file = open_rw("/data/a").await;
        file.write_all_at(b"abc".to_vec(), 0).await.unwrap();
        file.sync_all().await.unwrap();
        assert_eq!(disk.snapshot().read("/data/a"), None);
        sync_dir("/data").await;
        assert_eq!(disk.snapshot().read("/data/a"), Some(&b"abc"[..]));
    });
}

#[test]
fn rename_and_unlink_wait_for_directory_syncs() {
    run(2, async |disk| {
        disk.create_dir_all("/data/old").unwrap();
        disk.create_dir_all("/data/new").unwrap();
        let file = open_rw("/data/old/f").await;
        file.sync_all().await.unwrap();
        sync_dir("/data/old").await;

        compio::fs::rename("/data/old/f", "/data/new/f")
            .await
            .unwrap();
        let image = disk.snapshot();
        assert!(image.entry("/data/old/f").is_some());
        assert!(image.entry("/data/new/f").is_none());
        // One of the two directories is not enough.
        sync_dir("/data/new").await;
        assert!(disk.snapshot().entry("/data/old/f").is_some());
        sync_dir("/data/old").await;
        let image = disk.snapshot();
        assert!(image.entry("/data/old/f").is_none());
        assert!(image.entry("/data/new/f").is_some());

        compio::fs::remove_file("/data/new/f").await.unwrap();
        assert!(disk.snapshot().entry("/data/new/f").is_some());
        sync_dir("/data/new").await;
        assert!(disk.snapshot().entry("/data/new/f").is_none());
    });
}

#[test]
fn sync_data_makes_a_shrink_durable_and_keeps_metadata_pending() {
    run(3, async |disk| {
        let mut file = open_rw("/data/f").await;
        sync_dir("/data").await;
        file.write_all_at(vec![7; 100], 0).await.unwrap();
        file.sync_data().await.unwrap();
        // Growth is durable with sync_data.
        assert_eq!(disk.snapshot().read("/data/f").unwrap().len(), 100);

        file.set_len(10).await.unwrap();
        file.set_permissions(Permissions::from_mode(0o600))
            .await
            .unwrap();
        file.sync_data().await.unwrap();
        // The shrink is durable too, as on Linux; the mode is not.
        let image = disk.snapshot();
        assert_eq!(image.read("/data/f").unwrap(), &[7; 10][..]);
        assert!(matches!(
            image.entry("/data/f"),
            Some(compio_sim::fs::ImageEntry::File { mode: 0o644, .. })
        ));

        file.sync_all().await.unwrap();
        let image = disk.snapshot();
        assert_eq!(image.read("/data/f").unwrap(), &[7; 10][..]);
        assert!(matches!(
            image.entry("/data/f"),
            Some(compio_sim::fs::ImageEntry::File { mode: 0o600, .. })
        ));
    });
}

/// What a power loss left of four unsynced sectors over a synced file of
/// one sector of `a`s.
fn power_loss_outcome(seed: u64) -> Vec<u8> {
    run(seed, async |disk| {
        let mut file = open_rw("/data/f").await;
        file.write_all_at(vec![b'a'; 512], 0).await.unwrap();
        file.sync_all().await.unwrap();
        sync_dir("/data").await;
        file.write_all_at(vec![b'b'; 2048], 0).await.unwrap();
        disk.power_loss();
        read("/data/f").await
    })
}

#[test]
fn power_loss_loses_keeps_or_tears_by_sector() {
    let mut seen = BTreeSet::new();
    for seed in 0..200 {
        let data = power_loss_outcome(seed);
        assert!(data.len() == 512 || data.len() == 2048, "{}", data.len());
        for (i, sector) in data.chunks(512).enumerate() {
            let first = sector[0];
            assert!(sector.iter().all(|b| *b == first), "sector {i} is mixed");
            let allowed: &[u8] = if i == 0 { b"ab" } else { b"b\0" };
            assert!(allowed.contains(&first), "sector {i} holds {first}");
        }
        seen.insert(data);
    }
    let lost = vec![b'a'; 512];
    let kept = vec![b'b'; 2048];
    assert!(seen.contains(&lost), "some seed loses the write");
    assert!(seen.contains(&kept), "some seed keeps the write");
    assert!(
        seen.len() > 4,
        "torn and zero-tail outcomes too: {}",
        seen.len()
    );
    // The same seed gives the same outcome.
    assert_eq!(power_loss_outcome(17), power_loss_outcome(17));
}

#[test]
fn pending_directory_changes_survive_as_a_prefix() {
    let mut seen = BTreeSet::new();
    for seed in 0..64 {
        let names = run(seed, async |disk| {
            for name in ["a", "b", "c"] {
                open_rw(&format!("/data/{name}")).await;
            }
            disk.power_loss();
            let mut names: Vec<_> = compio::fs::read_dir("/data")
                .await
                .unwrap()
                .map(|e| e.file_name().into_string().unwrap())
                .collect();
            names.sort();
            names
        });
        assert!(
            ["", "a", "ab", "abc"].contains(&names.concat().as_str()),
            "{names:?}"
        );
        seen.insert(names);
    }
    assert_eq!(seen.len(), 4);
}

#[test]
fn fail_at_counts_filtered_ops() {
    run(4, async |disk| {
        let writes = OpFilter::any().under("/data/log").kinds([DiskOp::Write]);
        let mut log = open_rw("/data/log").await;
        let mut other = open_rw("/data/other").await;
        disk.fail_at(2, libc::EIO, writes.clone());
        log.write_all_at(b"1".to_vec(), 0).await.unwrap();
        other.write_all_at(b"x".to_vec(), 0).await.unwrap();
        let err = log.write_all_at(b"2".to_vec(), 1).await.0.unwrap_err();
        assert_eq!(err.raw_os_error(), Some(libc::EIO));
        log.write_all_at(b"3".to_vec(), 1).await.unwrap();
        assert_eq!(read("/data/log").await, b"13");
        assert_eq!(disk.ops(&writes), 3);

        let trace = disk.trace("/data/log");
        let results: Vec<_> = trace
            .iter()
            .filter(|e| e.kind == DiskOp::Write)
            .map(|e| e.result)
            .collect();
        assert_eq!(results, [Some(Ok(1)), Some(Err(libc::EIO)), Some(Ok(1))]);
        assert_eq!(trace[0].kind, DiskOp::Open);
    });
}

#[test]
fn crash_at_loses_power_and_waits_for_restart() {
    run(5, async |disk| {
        let mut file = open_rw("/data/f").await;
        sync_dir("/data").await;
        file.write_all_at(b"synced".to_vec(), 0).await.unwrap();
        file.sync_all().await.unwrap();
        disk.crash_at(1, CrashPoint::Before, OpFilter::any().kinds([DiskOp::Sync]));
        file.write_all_at(b"SYNCED".to_vec(), 0).await.unwrap();
        let err = file.sync_all().await.unwrap_err();
        assert_eq!(err.raw_os_error(), Some(libc::EIO));
        assert!(disk.is_crashed());
        assert_eq!(
            File::open("/data/f").await.unwrap_err().raw_os_error(),
            Some(libc::EIO)
        );
        disk.restart();
        assert!(!disk.is_crashed());
        let err = file.sync_all().await.unwrap_err();
        assert_eq!(err.raw_os_error(), Some(libc::EBADF));
        let data = read("/data/f").await;
        assert!(data == b"synced" || data == b"SYNCED", "{data:?}");
    });
}

#[test]
fn pause_at_holds_an_op() {
    run(6, async |disk| {
        let file = open_rw("/data/f").await;
        disk.pause_at(
            1,
            Duration::from_secs(5),
            OpFilter::any().kinds([DiskOp::Sync]),
        );
        let start = compio_sim::time::elapsed();
        file.sync_all().await.unwrap();
        assert!(compio_sim::time::elapsed() - start >= Duration::from_secs(5));
    });
}

#[test]
fn edited_images_boot() {
    run(7, async |disk| {
        let mut file = open_rw("/data/manifest").await;
        file.write_all_at(b"0123456789".to_vec(), 0).await.unwrap();
        file.sync_all().await.unwrap();
        sync_dir("/data").await;

        let mut image: DiskImage = disk.snapshot();
        image.truncate("/data/manifest", 4);
        image.corrupt("/data/manifest", 0..1);
        image.write("/data/new", 2, b"x");
        disk.boot(&image);

        assert_eq!(read("/data/manifest").await, [!b'0', b'1', b'2', b'3']);
        assert_eq!(read("/data/new").await, b"\0\0x");
        assert_eq!(disk.snapshot(), image);
    });
}

#[test]
fn locks_conflict_between_opens_and_power_loss_releases_them() {
    run(8, async |disk| {
        let a = open_rw("/data/lock").await;
        let b = open_rw("/data/lock").await;
        assert!(a.try_lock().await.unwrap());
        assert!(!b.try_lock_shared().await.unwrap());

        let waiter = compio::runtime::spawn(async move {
            b.lock().await.unwrap();
            b
        });
        compio::time::sleep(Duration::from_millis(10)).await;
        assert!(!waiter.is_finished());
        a.unlock().await.unwrap();
        let b = waiter.await.unwrap();
        assert!(!a.try_lock().await.unwrap());

        disk.power_loss();
        assert!(a.try_lock().await.unwrap());
        drop(b);
    });
}

#[test]
fn read_dir_lists_live_entries() {
    run(9, async |disk| {
        disk.create_dir_all("/data/sub").unwrap();
        open_rw("/data/f").await;
        let mut entries: Vec<_> = compio::fs::read_dir("/data")
            .await
            .unwrap()
            .map(|e| (e.file_name().into_string().unwrap(), e.file_type().is_dir()))
            .collect();
        entries.sort();
        assert_eq!(
            entries,
            [("f".to_string(), false), ("sub".to_string(), true)]
        );
        let err = compio::fs::read_dir("/data/f").await.unwrap_err();
        assert_eq!(err.raw_os_error(), Some(libc::ENOTDIR));
        assert_eq!(
            compio::fs::read_dir("/nope").await.unwrap_err().kind(),
            ErrorKind::NotFound
        );
    });
}

#[test]
// Calls `posix_fadvise` as a program would.
#[allow(unsafe_code)]
fn fadvise_is_traced_and_changes_nothing() {
    use std::os::fd::AsRawFd;

    run(9, async |disk| {
        let mut file = open_rw("/data/table").await;
        file.write_all_at(b"abc".to_vec(), 0).await.unwrap();
        let fd = file.as_raw_fd();
        // SAFETY: `fd` is the open file's.
        let advise = |offset, len, advice| unsafe { libc::posix_fadvise(fd, offset, len, advice) };
        assert_eq!(advise(0, 0, libc::POSIX_FADV_RANDOM), 0);
        assert_eq!(advise(0, 3, libc::POSIX_FADV_SEQUENTIAL), 0);
        assert_eq!(advise(0, 0, 99), libc::EINVAL);
        assert_eq!(advise(0, -1, libc::POSIX_FADV_NORMAL), libc::EINVAL);

        let advised: Vec<_> = disk
            .trace("/data/table")
            .into_iter()
            .filter(|e| e.kind == DiskOp::Advise)
            .map(|e| (e.advice, e.offset, e.len, e.result))
            .collect();
        assert_eq!(
            advised,
            [
                (Some(libc::POSIX_FADV_RANDOM), Some(0), Some(0), Some(Ok(0))),
                (
                    Some(libc::POSIX_FADV_SEQUENTIAL),
                    Some(0),
                    Some(3),
                    Some(Ok(0))
                ),
            ]
        );
        assert_eq!(disk.ops(&OpFilter::any().kinds([DiskOp::Advise])), 2);
        assert_eq!(read("/data/table").await, b"abc");

        // Like any op, it can be made to fail.
        disk.fail_at(1, libc::EIO, OpFilter::any().kinds([DiskOp::Advise]));
        assert_eq!(advise(0, 0, libc::POSIX_FADV_RANDOM), libc::EIO);
    });
}

#[test]
#[allow(unsafe_code)]
fn fadvise_on_a_socket_does_nothing() {
    use std::os::fd::AsRawFd;

    run(10, async |_| {
        let socket = compio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        // As on Linux (6.18): the advice is taken, and checked, but does
        // nothing; the socket isn't a file on the disk.
        let fd = socket.as_raw_fd();
        // SAFETY: the fd is the socket's.
        let res = unsafe { libc::posix_fadvise(fd, 0, 0, libc::POSIX_FADV_RANDOM) };
        assert_eq!(res, 0);
        // SAFETY: as above.
        let res = unsafe { libc::posix_fadvise(fd, 0, 0, 99) };
        assert_eq!(res, libc::EINVAL);
    });
}

#[test]
fn a_stopped_process_leaves_its_files_readable_in_the_disk_image() {
    let mut sim = Builder::new().build().unwrap();
    sim.block_on(async {
        let dc = compio_sim::machine::add_datacenter();
        let m = compio_sim::machine::add("replica", dc);
        let disk = Disk::from_machine(m);
        disk.create_dir_all("/data").unwrap();
        let replica = compio_sim::process::spawn_on(m, "replica", || async {
            let mut file = open_rw("/data/log").await;
            file.write_all_at(b"entry".to_vec(), 0).await.unwrap();
            std::future::pending::<()>().await;
        });
        while disk.image().read("/data/log") != Some(&b"entry"[..]) {
            compio::time::sleep(Duration::from_millis(1)).await;
        }
        compio_sim::process::kill(replica);
        // The page cache outlives the process; nothing was synced.
        assert_eq!(disk.image().read("/data/log"), Some(&b"entry"[..]));
        assert_eq!(disk.snapshot().read("/data/log"), None);
        // A power loss leaves only the durable state.
        compio_sim::machine::kill(m);
        assert_eq!(disk.image().read("/data/log"), None);
    })
    .unwrap();
}

/// A synced file and a synced directory whose own name is not durable:
/// `/data/d` waits for a sync of `/data`.
async fn file_in_unsynced_dir() {
    compio::fs::create_dir("/data/d").await.unwrap();
    let mut file = open_rw("/data/d/f").await;
    file.write_all_at(b"abc".to_vec(), 0).await.unwrap();
    file.sync_all().await.unwrap();
    sync_dir("/data/d").await;
}

#[test]
fn snapshot_leaves_out_files_under_a_directory_that_is_not_durable() {
    run(4, async |disk| {
        file_in_unsynced_dir().await;
        let image = disk.snapshot();
        assert!(image.entry("/data").is_some());
        assert!(image.entry("/data/d").is_none());
        assert!(image.entry("/data/d/f").is_none());
        // Reads still see both.
        let live = disk.image();
        assert!(live.entry("/data/d").is_some());
        assert_eq!(live.read("/data/d/f"), Some(&b"abc"[..]));

        // The image boots, and holds nothing unreachable.
        disk.boot(&image);
        let err = File::open("/data/d/f").await.unwrap_err();
        assert_eq!(err.kind(), ErrorKind::NotFound);
        assert_eq!(disk.snapshot(), image);
        assert_eq!(disk.image(), image);

        // Once `/data` is synced, the directory and its file are durable.
        disk.boot(&live);
        assert_eq!(disk.snapshot(), live);
    });
}

#[test]
fn snapshot_and_power_loss_agree_on_unsynced_directories() {
    let mut outcomes = BTreeSet::new();
    for seed in 0..32 {
        outcomes.insert(run(seed, async |disk| {
            file_in_unsynced_dir().await;
            let snapshot = disk.snapshot();
            let live = disk.image();
            disk.power_loss();
            // The power loss kept the pending name of `/data/d`, or lost it
            // and `/data/d/f` with it, as the snapshot does.
            let after = disk.image();
            assert_eq!(disk.snapshot(), after);
            let kept = if after == snapshot {
                false
            } else {
                assert_eq!(after, live);
                true
            };
            let found = File::open("/data/d/f").await.is_ok();
            assert_eq!(found, kept);
            kept
        }));
    }
    assert_eq!(outcomes.len(), 2, "both outcomes over the seeds");
}

/// Replace `/data/f` (two durable sectors of `a`s) by writing four sectors of
/// `b`s to a temporary file and renaming it over, with no fsync, under
/// `ordering`; then lose power and read `/data/f` back.
fn replace_via_rename(seed: u64, ordering: RenameOrdering, target: &str) -> Vec<u8> {
    run(seed, async |disk| {
        disk.set_rename_ordering(ordering);
        let mut file = open_rw("/data/f").await;
        file.write_all_at(vec![b'a'; 1024], 0).await.unwrap();
        file.sync_all().await.unwrap();
        sync_dir("/data").await;

        let mut tmp = open_rw("/data/f.tmp").await;
        tmp.write_all_at(vec![b'b'; 2048], 0).await.unwrap();
        compio::fs::rename("/data/f.tmp", target).await.unwrap();
        disk.power_loss();
        match File::open(target).await {
            Ok(file) => file.read_to_end_at(Vec::new(), 0).await.unwrap().1,
            Err(e) if e.kind() == ErrorKind::NotFound => Vec::new(),
            Err(e) => panic!("open {target}: {e}"),
        }
    })
}

#[test]
fn rename_ordering_is_strict_by_default() {
    run(1, async |disk| {
        assert_eq!(disk.rename_ordering(), RenameOrdering::Strict);
        disk.set_rename_ordering(RenameOrdering::Lenient);
        assert_eq!(disk.rename_ordering(), RenameOrdering::Lenient);
        disk.power_loss();
        disk.restart();
        assert_eq!(disk.rename_ordering(), RenameOrdering::Lenient);
    });
}

#[test]
fn lenient_rename_over_keeps_the_old_or_the_whole_new_file() {
    let old = vec![b'a'; 1024];
    let new = vec![b'b'; 2048];
    let mut seen = BTreeSet::new();
    for seed in 0..200 {
        let data = replace_via_rename(seed, RenameOrdering::Lenient, "/data/f");
        assert!(
            data == old || data == new,
            "seed {seed}: {} bytes, neither the old nor the new file",
            data.len()
        );
        seen.insert(data);
    }
    assert!(seen.contains(&old), "some seed loses the rename");
    assert!(seen.contains(&new), "some seed keeps the rename");
    // The same seed gives the same outcome.
    assert_eq!(
        replace_via_rename(17, RenameOrdering::Lenient, "/data/f"),
        replace_via_rename(17, RenameOrdering::Lenient, "/data/f")
    );
}

#[test]
fn strict_rename_over_can_keep_the_rename_without_the_data() {
    let old = vec![b'a'; 1024];
    let new = vec![b'b'; 2048];
    let mut torn = 0;
    for seed in 0..200 {
        let data = replace_via_rename(seed, RenameOrdering::Strict, "/data/f");
        if data != old && data != new {
            torn += 1;
        }
    }
    assert!(
        torn > 0,
        "some seed keeps the rename but not all of its data"
    );
}

#[test]
fn lenient_rename_to_a_new_name_is_not_ordered() {
    let new = vec![b'b'; 2048];
    let mut torn = 0;
    for seed in 0..200 {
        let data = replace_via_rename(seed, RenameOrdering::Lenient, "/data/g");
        if !data.is_empty() && data != new {
            torn += 1;
        }
    }
    assert!(torn > 0, "a rename that replaces nothing orders no data");
}

#[test]
fn lenient_rename_does_not_order_writes_made_after_it() {
    let mut seen = BTreeSet::new();
    for seed in 0..200 {
        let data = run(seed, async |disk| {
            disk.set_rename_ordering(RenameOrdering::Lenient);
            let mut file = open_rw("/data/f").await;
            file.write_all_at(vec![b'a'; 512], 0).await.unwrap();
            file.sync_all().await.unwrap();
            sync_dir("/data").await;

            let mut tmp = open_rw("/data/f.tmp").await;
            tmp.write_all_at(vec![b'b'; 512], 0).await.unwrap();
            compio::fs::rename("/data/f.tmp", "/data/f").await.unwrap();
            tmp.write_all_at(vec![b'c'; 512], 512).await.unwrap();
            disk.power_loss();
            read("/data/f").await
        });
        if data.starts_with(&[b'b'; 512]) {
            // The rename survived with its data; the later write may not.
            assert!(
                data.len() == 512 || data[512..].iter().all(|b| *b == b'c' || *b == 0),
                "seed {seed}: the tail holds {:?}",
                &data[512..]
            );
        } else {
            assert_eq!(data, vec![b'a'; 512], "seed {seed}");
        }
        seen.insert(data.len());
    }
    assert!(seen.contains(&512), "some seed loses the later write");
    assert!(seen.contains(&1024), "some seed keeps the later write");
}

#[test]
fn a_write_at_a_huge_offset_runs_out_of_space_without_allocating() {
    run(0, async |disk| {
        disk.set_capacity(1 << 20);
        let mut file = open_rw("/data/big").await;
        let BufResult(res, _) = file.write_at(b"ab".to_vec(), 1 << 40).await;
        assert_eq!(res.unwrap_err().raw_os_error(), Some(libc::ENOSPC));
        assert_eq!(
            file.metadata().await.unwrap().len(),
            0,
            "nothing was written"
        );
    });
}

async fn open_with(path: &str, flags: i32) -> File {
    OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .custom_flags(flags)
        .open(path)
        .await
        .unwrap()
}

/// What a power loss leaves of a four-sector write over a synced sector,
/// through a file opened with `flags`.
fn power_loss_after_write(seed: u64, flags: i32) -> Vec<u8> {
    run(seed, async |disk| {
        let mut file = open_with("/data/f", flags).await;
        file.write_all_at(vec![b'a'; 512], 0).await.unwrap();
        file.sync_all().await.unwrap();
        sync_dir("/data").await;
        file.write_all_at(vec![b'b'; 2048], 0).await.unwrap();
        disk.power_loss();
        read("/data/f").await
    })
}

#[test]
fn a_synchronous_write_survives_a_power_loss_and_a_plain_one_may_not() {
    let mut plain_lost = false;
    for seed in 0..32 {
        for flags in [libc::O_DSYNC, libc::O_SYNC] {
            let data = power_loss_after_write(seed, flags);
            assert_eq!(data, vec![b'b'; 2048], "seed {seed}, flags {flags:#o}");
        }
        plain_lost |= power_loss_after_write(seed, 0) != vec![b'b'; 2048];
    }
    assert!(plain_lost, "some seed loses part of a plain write");
}

#[test]
fn an_o_sync_write_makes_the_metadata_durable_and_an_o_dsync_one_does_not() {
    for (flags, durable_mode) in [(libc::O_SYNC, 0o600), (libc::O_DSYNC, 0o644)] {
        run(0, async |disk| {
            let mut file = open_with("/data/f", flags).await;
            sync_dir("/data").await;
            file.set_permissions(Permissions::from_mode(0o600))
                .await
                .unwrap();
            file.write_all_at(b"x".to_vec(), 0).await.unwrap();
            let image = disk.snapshot();
            assert_eq!(image.read("/data/f").unwrap(), b"x");
            let Some(ImageEntry::File { mode, .. }) = image.entry("/data/f") else {
                panic!("/data/f is not a durable file");
            };
            assert_eq!(*mode, durable_mode, "flags {flags:#o}");
        });
    }
}

#[test]
fn a_new_o_dsync_file_waits_for_its_directory_sync() {
    run(0, async |disk| {
        let mut file = open_with("/data/new", libc::O_DSYNC).await;
        file.write_all_at(b"x".to_vec(), 0).await.unwrap();
        // The data is durable, but the name is not, so a power loss can
        // still take the file.
        assert!(disk.snapshot().entry("/data/new").is_none());
        sync_dir("/data").await;
        assert_eq!(disk.snapshot().read("/data/new").unwrap(), b"x");
    });
}
