//! Renames between hard links of one file.

use std::os::unix::fs::MetadataExt;

use compio::fs;
use compio::io::AsyncWriteAtExt;
use compio_sim_conformance::{Scratch, conformance};

conformance! {
    /// Pins: renaming a file onto another hard link of the same file does nothing: both names stay.
    async fn rename_onto_another_link_of_the_same_file_keeps_both() {
        let dir = Scratch::new();
        let (a, b) = (dir.join("a"), dir.join("b"));
        let mut file = fs::File::create(&a).await.unwrap();
        file.write_all_at(b"one".to_vec(), 0).await.0.unwrap();
        file.close().await.unwrap();
        fs::hard_link(&a, &b).await.unwrap();
        fs::rename(&a, &b).await.unwrap();
        assert_eq!(fs::metadata(&a).await.unwrap().nlink(), 2, "the source name is gone");
        assert_eq!(fs::metadata(&b).await.unwrap().nlink(), 2);
    }
}
