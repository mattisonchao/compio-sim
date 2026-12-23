//! Disk images: the files of a disk as a snapshot or an image takes them, and booting one.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::Duration;

use super::content::Content;
use super::namespace::tree_of;
use super::path::parent;
use super::{Fs, Inode, Kind};

/// An entry of a [`DiskImage`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum ImageEntry {
    /// A regular file with its content and permission bits.
    File {
        /// The content.
        data: Vec<u8>,
        /// The permission bits.
        mode: u32,
    },
    /// A directory with its permission bits.
    Dir {
        /// The permission bits.
        mode: u32,
    },
    /// A symbolic link.
    Symlink {
        /// Where it points.
        target: PathBuf,
    },
}

/// The files of a disk. [`Disk::snapshot`](crate::fs::Disk::snapshot) takes
/// the durable state, as a power loss right now would keep it with every
/// unsynced write lost; [`Disk::image`](crate::fs::Disk::image) takes what
/// reads see now. Either can be edited and booted with
/// [`Disk::boot`](crate::fs::Disk::boot).
///
/// Hard links become independent files.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DiskImage {
    pub(super) entries: BTreeMap<PathBuf, ImageEntry>,
}

impl DiskImage {
    /// The paths in the image, in order.
    #[must_use]
    pub fn list(&self) -> Vec<PathBuf> {
        self.entries.keys().cloned().collect()
    }

    /// The entry at `path`.
    pub fn entry(&self, path: impl AsRef<Path>) -> Option<&ImageEntry> {
        self.entries.get(path.as_ref())
    }

    /// The content of the file at `path`.
    pub fn read(&self, path: impl AsRef<Path>) -> Option<&[u8]> {
        match self.entries.get(path.as_ref()) {
            Some(ImageEntry::File { data, .. }) => Some(data),
            _ => None,
        }
    }

    fn file_mut(&mut self, path: &Path) -> &mut Vec<u8> {
        match self
            .entries
            .entry(path.to_path_buf())
            .or_insert(ImageEntry::File {
                data: Vec::new(),
                mode: 0o644,
            }) {
            ImageEntry::File { data, .. } => data,
            _ => panic!("compio-sim: {} is not a file in the image", path.display()),
        }
    }

    /// Write `bytes` at `offset` of the file at `path`, creating it (but not
    /// its directories) and extending it with zeros as needed.
    pub fn write(&mut self, path: impl AsRef<Path>, offset: usize, bytes: &[u8]) {
        let data = self.file_mut(path.as_ref());
        if data.len() < offset + bytes.len() {
            data.resize(offset + bytes.len(), 0);
        }
        data[offset..offset + bytes.len()].copy_from_slice(bytes);
    }

    /// Cut or extend (with zeros) the file at `path` to `len` bytes.
    pub fn truncate(&mut self, path: impl AsRef<Path>, len: usize) {
        self.file_mut(path.as_ref()).resize(len, 0);
    }

    /// Overwrite `range` of the file at `path` with zeros.
    pub fn zero(&mut self, path: impl AsRef<Path>, range: std::ops::Range<usize>) {
        let data = self.file_mut(path.as_ref());
        let end = range.end.min(data.len());
        data[range.start.min(end)..end].fill(0);
    }

    /// Flip every bit of `range` of the file at `path`.
    pub fn corrupt(&mut self, path: impl AsRef<Path>, range: std::ops::Range<usize>) {
        let data = self.file_mut(path.as_ref());
        let end = range.end.min(data.len());
        for b in &mut data[range.start.min(end)..end] {
            *b = !*b;
        }
    }

    /// Remove `path` and everything under it.
    pub fn remove(&mut self, path: impl AsRef<Path>) {
        let path = path.as_ref();
        self.entries.retain(|p, _| !p.starts_with(path));
    }
}

impl Fs {
    /// Replace everything with `image`, durable at once.
    pub(crate) fn boot(&mut self, image: &DiskImage) {
        self.entries.clear();
        self.durable.clear();
        self.pending.clear();
        self.inodes.clear();
        for (path, entry) in &image.entries {
            let (kind, mode) = match entry {
                ImageEntry::File { mode, .. } => (Kind::File, *mode),
                ImageEntry::Dir { mode } => (Kind::Dir, *mode),
                ImageEntry::Symlink { .. } => (Kind::Symlink, 0o777),
            };
            let ino = match host_tmp_ino(path, entry) {
                Some(ino) => ino,
                None => {
                    self.next_ino += 1;
                    self.next_ino
                }
            };
            let mut inode = Inode::new(kind, mode, Duration::ZERO);
            match entry {
                ImageEntry::File { data, .. } => {
                    inode.data = Content::from_vec(data.clone());
                    inode.durable = inode.data.clone();
                }
                ImageEntry::Symlink { target } => inode.target = target.clone(),
                ImageEntry::Dir { .. } => {}
            }
            self.inodes.insert(ino, inode);
            self.entries.insert(path.clone(), ino);
        }
        if !self.entries.contains_key(Path::new("/")) {
            self.next_ino += 1;
            self.inodes
                .insert(self.next_ino, Inode::new(Kind::Dir, 0o755, Duration::ZERO));
            self.entries.insert(PathBuf::from("/"), self.next_ino);
        }
        // An entry under a directory the image lacks, or under a file, can't
        // be reached: it is left out, as `snapshot` and `image` leave it out,
        // so a directory made there later is empty.
        let reachable: BTreeMap<PathBuf, u64> = self
            .reachable(&self.entries)
            .map(|(path, ino)| (path.clone(), *ino))
            .collect();
        self.entries = reachable.into();
        let named: BTreeSet<u64> = self.entries.values().copied().collect();
        self.inodes.retain(|ino, _| named.contains(ino));
        self.durable = tree_of(&self.entries);
    }

    /// The durable state, as a power loss now would keep it with every
    /// unsynced write lost.
    pub(crate) fn snapshot(&self) -> DiskImage {
        self.image_of(&self.durable_paths(), true)
    }

    /// The state reads see now, unsynced changes included.
    pub(crate) fn image(&self) -> DiskImage {
        self.image_of(&self.entries, false)
    }

    /// The entries of `names` reachable from `/`: an entry whose parent is
    /// missing, or is not a directory, is left out with everything under it.
    pub(super) fn reachable<'a>(
        &'a self,
        names: &'a BTreeMap<PathBuf, u64>,
    ) -> impl Iterator<Item = (&'a PathBuf, &'a u64)> {
        // Paths sort component by component, so a parent comes before its
        // children.
        let mut dirs = BTreeSet::new();
        names.iter().filter(move |(path, ino)| {
            let kept = path.as_path() == Path::new("/") || dirs.contains(&parent(path));
            if kept && self.inodes[*ino].kind == Kind::Dir {
                dirs.insert((*path).clone());
            }
            kept
        })
    }

    fn image_of(&self, names: &BTreeMap<PathBuf, u64>, durable: bool) -> DiskImage {
        let mut image = DiskImage::default();
        for (path, ino) in self.reachable(names) {
            let inode = &self.inodes[ino];
            let (data, mode) = if durable {
                (&inode.durable, inode.durable_mode)
            } else {
                (&inode.data, inode.mode)
            };
            let entry = match inode.kind {
                // An image holds each file whole, holes as zeros.
                Kind::File => ImageEntry::File {
                    data: data.to_vec(),
                    mode,
                },
                Kind::Dir => ImageEntry::Dir { mode },
                Kind::Symlink => ImageEntry::Symlink {
                    target: inode.target.clone(),
                },
                Kind::Socket => continue,
            };
            image.entries.insert(path.clone(), entry);
        }
        image
    }
}

/// Where the inode numbers of the directories on the way to the host's
/// temporary directory start: far above the numbers other files take, so
/// that how deep the host's `TMPDIR` sits shifts no other inode number.
const HOST_TMP_INO: u64 = 1 << 48;

/// The directories every disk boots with, whatever the host.
pub(super) const STANDARD_DIRS: [&str; 3] = ["/tmp", "/var", "/var/tmp"];

/// The inode number of `path` if it is a directory on the way to the host's
/// temporary directory that the standard boot image doesn't have: one per
/// depth, from [`HOST_TMP_INO`] up. `None` for every other entry, which
/// takes the next number in order.
fn host_tmp_ino(path: &Path, entry: &ImageEntry) -> Option<u64> {
    let ImageEntry::Dir { .. } = entry else {
        return None;
    };
    if path == Path::new("/") || STANDARD_DIRS.iter().any(|d| path == Path::new(d)) {
        return None;
    }
    if !std::env::temp_dir().starts_with(path) {
        return None;
    }
    let depth: u64 = path
        .components()
        .count()
        .try_into()
        .expect("a path has fewer than 2^64 components");
    Some(HOST_TMP_INO + depth)
}
