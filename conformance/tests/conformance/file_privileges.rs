//! A file's setuid and setgid bits, which a write or a truncate by a user
//! that isn't root takes away.

use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use compio::BufResult;
use compio::fs::{self, OpenOptions};
use compio::io::AsyncWriteAtExt;
use compio_sim_conformance::{Scratch, conformance};

async fn mode(path: &Path) -> u32 {
    fs::metadata(path).await.unwrap().permissions().mode() & 0o7777
}

/// A file at `path` with `content` and `mode`.
async fn make(path: &Path, content: &[u8], mode: u32) {
    fs::write(path, content.to_vec()).await.0.unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(mode))
        .await
        .unwrap();
}

conformance! {
    /// Pins: a write of at least one byte (in place or past the end), any
    /// set_len (shorter, longer or the same size) and an open with O_TRUNC
    /// (even of an empty file) clear setuid, and setgid when group execute
    /// is set; setgid without group execute stays. A write of nothing
    /// changes no bit.
    async fn a_write_or_truncate_drops_setuid_and_setgid() {
        let dir = Scratch::new();
        // (mode before, mode after a change)
        let modes = [(0o4755, 0o755), (0o2755, 0o755), (0o6755, 0o755), (0o2745, 0o2745)];
        let changes = ["write", "write past the end", "shrink", "grow", "same size", "O_TRUNC", "O_TRUNC empty"];
        for (i, (before, after)) in modes.into_iter().enumerate() {
            for (j, change) in changes.into_iter().enumerate() {
                let path = dir.join(&format!("f{i}{j}"));
                make(&path, if change == "O_TRUNC empty" { b"" } else { b"0123456789" }, before).await;
                if change.starts_with("O_TRUNC") {
                    OpenOptions::new().write(true).truncate(true).open(&path).await.unwrap();
                } else {
                    let f = OpenOptions::new().write(true).open(&path).await.unwrap();
                    match change {
                        "write" => (&f).write_all_at(b"ab".to_vec(), 0).await.0.unwrap(),
                        "write past the end" => (&f).write_all_at(b"ab".to_vec(), 100).await.0.unwrap(),
                        "shrink" => f.set_len(3).await.unwrap(),
                        "grow" => f.set_len(30).await.unwrap(),
                        _ => f.set_len(10).await.unwrap(),
                    }
                }
                assert_eq!(mode(&path).await, after, "{before:o} after {change}");
            }
            let path = dir.join(&format!("empty{i}"));
            make(&path, b"0123456789", before).await;
            let f = OpenOptions::new().write(true).open(&path).await.unwrap();
            let BufResult(r, _) = (&f).write_all_at(Vec::new(), 0).await;
            r.unwrap();
            assert_eq!(mode(&path).await, before, "{before:o} after a write of nothing");
        }
    }
}
