//! Scratch directories for tests that touch files.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

/// A uniquely named scratch directory, removed on drop.
pub struct Scratch {
    path: PathBuf,
}

impl Scratch {
    /// Creates a new empty scratch directory.
    ///
    /// # Panics
    ///
    /// Panics if the directory can't be created.
    pub fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let path =
            std::env::temp_dir().join(format!("compio-conformance-{}-{n}", std::process::id()));
        #[cfg(compio_sim)]
        compio_sim::fs::create_dir_all(&path).expect("create scratch dir");
        #[cfg(not(compio_sim))]
        {
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir(&path).expect("create scratch dir");
        }
        Self { path }
    }

    /// The directory path.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// A path inside the directory.
    #[must_use]
    pub fn join(&self, name: &str) -> PathBuf {
        self.path.join(name)
    }
}

impl Default for Scratch {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        // A simulated directory disappears with its simulation.
        #[cfg(not(compio_sim))]
        let _ = std::fs::remove_dir_all(&self.path);
    }
}
