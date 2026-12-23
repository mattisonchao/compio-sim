//! The live namespace, with how many names each inode has.

use std::collections::BTreeMap;
use std::ops::Deref;
use std::path::{Path, PathBuf};

/// The live namespace: each path's inode, and each inode's number of names.
///
/// Reads go to the map through `Deref`; every change goes through these
/// methods, which keep the counts, so a close or a `stat` learns whether an
/// inode is still named without walking every name.
#[derive(Debug, Clone, Default)]
pub(super) struct Names {
    map: BTreeMap<PathBuf, u64>,
    links: BTreeMap<u64, u32>,
}

impl Names {
    /// Name `path` `ino`, replacing what it named; returns that.
    pub(super) fn insert(&mut self, path: PathBuf, ino: u64) -> Option<u64> {
        *self.links.entry(ino).or_insert(0) += 1;
        let old = self.map.insert(path, ino);
        if let Some(old) = old {
            self.unlink(old);
        }
        old
    }

    /// Remove the name `path`; returns the inode it named.
    pub(super) fn remove(&mut self, path: &Path) -> Option<u64> {
        let old = self.map.remove(path);
        if let Some(old) = old {
            self.unlink(old);
        }
        old
    }

    pub(super) fn clear(&mut self) {
        self.map.clear();
        self.links.clear();
    }

    /// The number of names `ino` has.
    pub(super) fn links(&self, ino: u64) -> u32 {
        self.links.get(&ino).copied().unwrap_or(0)
    }

    fn unlink(&mut self, ino: u64) {
        let count = self.links.get_mut(&ino).expect("a named inode is counted");
        *count -= 1;
        if *count == 0 {
            self.links.remove(&ino);
        }
    }
}

impl From<BTreeMap<PathBuf, u64>> for Names {
    fn from(map: BTreeMap<PathBuf, u64>) -> Self {
        let mut links = BTreeMap::new();
        for ino in map.values() {
            *links.entry(*ino).or_insert(0) += 1;
        }
        Self { map, links }
    }
}

impl Deref for Names {
    type Target = BTreeMap<PathBuf, u64>;

    fn deref(&self) -> &Self::Target {
        &self.map
    }
}
