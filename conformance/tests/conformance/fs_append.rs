//! A log file shared by appenders and truncated under them, as logrotate's
//! copytruncate does.

use compio::fs::{File, OpenOptions};
use compio::io::AsyncWriteAtExt;
use compio_sim_conformance::{Scratch, conformance};

async fn appender(p: &std::path::Path) -> File {
    OpenOptions::new()
        .write(true)
        .create(true)
        .custom_flags(libc::O_APPEND)
        .open(p)
        .await
        .unwrap()
}

conformance! {
    /// Pins: two O_APPEND handles writing in turn each land at the current end: their writes follow one another whole.
    async fn appenders_take_turns_at_the_end() {
        let dir = Scratch::new();
        let p = dir.join("log");
        let (mut a, mut b) = (appender(&p).await, appender(&p).await);
        a.write_all_at(b"A1".to_vec(), 0).await.0.unwrap();
        b.write_all_at(b"B1".to_vec(), 0).await.0.unwrap();
        a.write_all_at(b"A2".to_vec(), 0).await.0.unwrap();
        assert_eq!(compio::fs::read(&p).await.unwrap(), b"A1B1A2");
    }

    /// Pins: after another handle truncates the file (set_len(0), or an open with O_TRUNC), an O_APPEND writer's next write lands at offset 0; a plain writer at its old offset leaves a hole of zeros.
    async fn an_appender_follows_a_truncation() {
        let dir = Scratch::new();
        let p = dir.join("log");
        let mut a = appender(&p).await;
        a.write_all_at(b"before".to_vec(), 0).await.0.unwrap();
        let t = OpenOptions::new().write(true).open(&p).await.unwrap();
        t.set_len(0).await.unwrap();
        a.write_all_at(b"yy".to_vec(), 9).await.0.unwrap();
        assert_eq!(compio::fs::read(&p).await.unwrap(), b"yy");
        drop(OpenOptions::new().write(true).truncate(true).open(&p).await.unwrap());
        a.write_all_at(b"zz".to_vec(), 0).await.0.unwrap();
        assert_eq!(a.metadata().await.unwrap().len(), 2);
        let mut w = OpenOptions::new().write(true).open(&p).await.unwrap();
        t.set_len(0).await.unwrap();
        w.write_all_at(b"q".to_vec(), 4).await.0.unwrap();
        assert_eq!(compio::fs::read(&p).await.unwrap(), b"\0\0\0\0q");
    }
}
