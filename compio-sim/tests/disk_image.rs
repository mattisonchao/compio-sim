//! Disk images: what `Disk::image` and `Disk::snapshot` take, and what
//! `Disk::boot` makes of an image, edited or not, with `--cfg compio_sim`.
#![cfg(all(compio_sim, target_os = "linux"))]

use std::io::ErrorKind;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;

use compio::fs::{OpenOptions, Permissions};
use compio::io::AsyncWriteAtExt;
use compio_sim::Builder;
use compio_sim::fs::{Disk, DiskImage, ImageEntry};

fn run<T>(f: impl AsyncFnOnce(Disk) -> T) -> T {
    let mut sim = Builder::new().seed(1).build().unwrap();
    sim.block_on(async {
        let disk = Disk::current();
        disk.create_dir_all("/data").unwrap();
        f(disk).await
    })
    .unwrap()
}

async fn read(path: &str) -> std::io::Result<Vec<u8>> {
    compio::fs::read(path).await
}

#[test]
fn an_image_boots_back_to_itself() {
    run(async |disk| {
        disk.create_dir_all("/data/empty").unwrap();
        let mut file = OpenOptions::new()
            .write(true)
            .create(true)
            .open("/data/f")
            .await
            .unwrap();
        file.write_all_at(b"abc".to_vec(), 0).await.unwrap();
        compio::fs::set_permissions("/data/f", Permissions::from_mode(0o600))
            .await
            .unwrap();
        compio::fs::symlink("f", "/data/link").await.unwrap();
        let image = disk.image();
        assert_eq!(
            image.entry("/data/link"),
            Some(&ImageEntry::Symlink {
                target: PathBuf::from("f")
            })
        );
        assert_eq!(
            image.entry("/data/f"),
            Some(&ImageEntry::File {
                data: b"abc".to_vec(),
                mode: 0o600
            })
        );

        disk.boot(&image);
        assert_eq!(disk.image(), image);
        assert_eq!(disk.snapshot(), image, "a booted image is durable");
        assert_eq!(read("/data/link").await.unwrap(), b"abc");
        let meta = compio::fs::metadata("/data/f").await.unwrap();
        assert_eq!(meta.permissions().mode() & 0o777, 0o600);
    });
}

#[test]
fn an_entry_whose_directory_is_missing_does_not_come_back_with_it() {
    run(async |disk| {
        let mut image: DiskImage = disk.image();
        image.write("/gone/f", 0, b"orphan");
        disk.boot(&image);
        let err = read("/gone/f").await.unwrap_err();
        assert_eq!(err.kind(), ErrorKind::NotFound);
        assert_eq!(disk.usage(), 0, "the orphan holds no bytes");

        // A new directory of that name is empty.
        compio::fs::create_dir("/gone").await.unwrap();
        let err = read("/gone/f").await.unwrap_err();
        assert_eq!(err.kind(), ErrorKind::NotFound);
        compio::fs::remove_dir("/gone").await.unwrap();
        assert_eq!(disk.image().entry("/gone/f"), None);
    });
}
