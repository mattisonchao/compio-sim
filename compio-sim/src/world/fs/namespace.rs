//! The namespaces: the live one reads see, the durable one a power loss
//! keeps, and the directory changes pending between them.
//!
//! The durable namespace is a tree of directory inodes, and each pending
//! change names its entries by the inode of their directory, so a directory
//! renamed or moved later still syncs the changes made under it.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::ops::Bound;
use std::path::{Path, PathBuf};

use super::path::parent;
use super::{Fs, Kind};

/// The durable namespace: each directory inode's entries, name to inode.
pub(super) type Tree = BTreeMap<u64, BTreeMap<OsString, u64>>;

/// A directory entry: the inode of its directory, and its name there.
type Slot = (u64, OsString);

/// A directory change, as a caller names it: by live path.
#[derive(Debug, Clone)]
pub(super) enum ChangeOp {
    Add { path: PathBuf, ino: u64 },
    Remove { path: PathBuf },
    Rename { from: PathBuf, to: PathBuf },
}

/// A directory change waiting for its directories to be synced.
#[derive(Debug, Clone)]
pub(super) struct Change {
    pub(super) op: DirOp,
    // Directories whose fsync the change still waits for.
    waiting: Vec<u64>,
    // A lenient rename over an existing file: the moved inode, and the number
    // below which its dirty changes are durable whenever this change is.
    pub(super) ordered: Option<(u64, u64)>,
}

/// A directory change, by the entries it touches.
#[derive(Debug, Clone)]
pub(super) enum DirOp {
    Add { slot: Slot, ino: u64 },
    Remove { slot: Slot },
    Rename { from: Slot, to: Slot, ino: u64 },
}

impl DirOp {
    fn slots(&self) -> Vec<&Slot> {
        match self {
            DirOp::Add { slot, .. } | DirOp::Remove { slot } => vec![slot],
            DirOp::Rename { from, to, .. } => vec![from, to],
        }
    }

    /// Apply the change to the durable namespace.
    pub(super) fn apply(&self, tree: &mut Tree) {
        match self {
            DirOp::Add { slot, ino } => {
                tree.entry(slot.0).or_default().insert(slot.1.clone(), *ino);
            }
            DirOp::Remove { slot } => {
                if let Some(dir) = tree.get_mut(&slot.0) {
                    dir.remove(&slot.1);
                }
            }
            DirOp::Rename { from, to, ino } => {
                let Some(dir) = tree.get_mut(&from.0) else {
                    return;
                };
                if dir.get(&from.1) != Some(ino) {
                    return;
                }
                dir.remove(&from.1);
                tree.entry(to.0).or_default().insert(to.1.clone(), *ino);
            }
        }
    }
}

/// Apply a directory change to the live namespace.
fn apply_live(entries: &mut BTreeMap<PathBuf, u64>, op: &ChangeOp) {
    match op {
        ChangeOp::Add { path, ino } => {
            entries.insert(path.clone(), *ino);
        }
        ChangeOp::Remove { path } => {
            entries.remove(path);
        }
        ChangeOp::Rename { from, to } => {
            let Some(ino) = entries.remove(from) else {
                return;
            };
            for replaced in under(entries, to) {
                entries.remove(&replaced);
            }
            entries.insert(to.clone(), ino);
            let moved = under(entries, from);
            for child in moved {
                let ino = entries.remove(&child).expect("child");
                entries.insert(to.join(child.strip_prefix(from).expect("child")), ino);
            }
        }
    }
}

/// The paths below `dir`, in order. Paths order component by component, so
/// they follow `dir` with nothing between: a walk from `dir` finds them all
/// without visiting the rest of the namespace.
fn under(entries: &BTreeMap<PathBuf, u64>, dir: &Path) -> Vec<PathBuf> {
    entries
        .range::<Path, _>((Bound::Excluded(dir), Bound::Unbounded))
        .take_while(|(p, _)| p.starts_with(dir))
        .map(|(p, _)| p.clone())
        .collect()
}

/// The durable tree of a namespace by path: each entry under the inode of
/// its parent directory. An entry whose parent is missing is left out.
pub(super) fn tree_of(entries: &BTreeMap<PathBuf, u64>) -> Tree {
    let mut tree = Tree::new();
    for (path, ino) in entries {
        let (Some(name), Some(dir)) = (path.file_name(), entries.get(&parent(path))) else {
            continue;
        };
        tree.entry(*dir)
            .or_default()
            .insert(name.to_os_string(), *ino);
    }
    tree
}

impl Fs {
    /// The inode of `/`.
    pub(super) fn root(&self) -> u64 {
        self.entries[Path::new("/")]
    }

    /// The entry a live path names.
    fn slot(&self, path: &Path) -> Slot {
        let dir = self.entries[&parent(path)];
        let name = path.file_name().expect("an entry has a name");
        (dir, name.to_os_string())
    }

    /// Record a directory change: apply it to the live namespace and queue it
    /// for the durable one until its directories are synced.
    pub(super) fn change(&mut self, op: ChangeOp) {
        self.change_ordered(op, None);
    }

    /// Record a directory change that, when it is durable, makes the dirty
    /// changes `ordered` names durable too.
    pub(super) fn change_ordered(&mut self, op: ChangeOp, ordered: Option<(u64, u64)>) {
        let dir_op = match &op {
            ChangeOp::Add { path, ino } => DirOp::Add {
                slot: self.slot(path),
                ino: *ino,
            },
            ChangeOp::Remove { path } => DirOp::Remove {
                slot: self.slot(path),
            },
            ChangeOp::Rename { from, to } => DirOp::Rename {
                from: self.slot(from),
                to: self.slot(to),
                ino: self.entries[from],
            },
        };
        let mut waiting: Vec<u64> = dir_op.slots().iter().map(|s| s.0).collect();
        waiting.dedup();
        // The inodes whose live names the change removes: only they can lose
        // their last reference to it.
        let lost = match &op {
            ChangeOp::Add { .. } => Vec::new(),
            ChangeOp::Remove { path } | ChangeOp::Rename { to: path, .. } => {
                let mut lost: Vec<u64> = self.entries.get(path).copied().into_iter().collect();
                lost.extend(under(&self.entries, path).iter().map(|p| self.entries[p]));
                lost
            }
        };
        apply_live(&mut self.entries, &op);
        let adds = matches!(dir_op, DirOp::Add { .. });
        self.pending.push(Change {
            op: dir_op,
            waiting,
            ordered,
        });
        // An unlink or a rename over another entry may drop an inode's last
        // name.
        if !adds && lost.iter().any(|&ino| self.may_free(ino)) {
            self.collect();
        }
    }

    /// Make the changes of directory inode `dir` durable.
    ///
    /// Changes become durable in the order they were made: one that still
    /// waits for another directory holds back every later change to the same
    /// entries, so a name reused after a cross-directory rename can't reach
    /// the disk before the rename does.
    pub(super) fn sync_dir(&mut self, dir: u64) {
        for change in &mut self.pending {
            change.waiting.retain(|d| *d != dir);
        }
        let mut held: BTreeSet<Slot> = BTreeSet::new();
        let mut rest = Vec::new();
        for change in std::mem::take(&mut self.pending) {
            let slots = change.op.slots();
            if change.waiting.is_empty() && slots.iter().all(|s| !held.contains(*s)) {
                // A lenient rename reaches the disk after the moved file's
                // changes made before it.
                if let Some((ino, upto)) = change.ordered
                    && let Some(inode) = self.inodes.get_mut(&ino)
                {
                    inode.persist_before(upto);
                }
                change.op.apply(&mut self.durable);
            } else {
                held.extend(slots.into_iter().cloned());
                rest.push(change);
            }
        }
        self.pending = rest;
        self.collect();
    }

    /// Whether inode `ino` is closed and nothing refers to it: the next
    /// [`collect`](Self::collect) frees it.
    ///
    /// Every change that can drop a reference collects, so an inode nothing
    /// refers to never outlives it. A change can then free only an inode it
    /// dropped a reference to: when none of those may be freed, a collect
    /// would find nothing, and the caller skips it.
    pub(super) fn may_free(&self, ino: u64) -> bool {
        self.inodes.get(&ino).is_some_and(|inode| inode.opens == 0) && !self.referenced(ino)
    }

    /// Whether a live name, durable entry or pending change refers to `ino`,
    /// as [`collect`](Self::collect) counts it.
    fn referenced(&self, ino: u64) -> bool {
        self.entries.values().any(|&i| i == ino)
            || self
                .durable
                .values()
                .any(|children| children.values().any(|&i| i == ino))
            || self.pending.iter().any(|change| {
                matches!(&change.op, DirOp::Add { ino: i, .. } | DirOp::Rename { ino: i, .. } if *i == ino)
            })
    }

    /// Free every inode that no live name, durable entry, pending change or
    /// open handle refers to.
    pub(super) fn collect(&mut self) {
        loop {
            // Sorted for lookups: cheaper to build at every call than a set.
            let mut used: Vec<u64> = self.entries.values().copied().collect();
            for children in self.durable.values() {
                used.extend(children.values().copied());
            }
            for change in &self.pending {
                if let DirOp::Add { ino, .. } | DirOp::Rename { ino, .. } = &change.op {
                    used.push(*ino);
                }
            }
            used.sort_unstable();
            let before = self.inodes.len();
            self.inodes
                .retain(|ino, inode| inode.opens > 0 || used.binary_search(ino).is_ok());
            let inodes = &self.inodes;
            self.durable.retain(|dir, _| inodes.contains_key(dir));
            // A freed directory may have held the last entry of another.
            if self.inodes.len() == before {
                return;
            }
        }
    }

    /// The durable namespace by path: the entries reachable from `/`.
    pub(super) fn durable_paths(&self) -> BTreeMap<PathBuf, u64> {
        let root = self.root();
        let mut paths = BTreeMap::from([(PathBuf::from("/"), root)]);
        let mut seen = BTreeSet::from([root]);
        let mut dirs = vec![(PathBuf::from("/"), root)];
        while let Some((path, dir)) = dirs.pop() {
            let Some(children) = self.durable.get(&dir) else {
                continue;
            };
            for (name, ino) in children {
                let Some(inode) = self.inodes.get(ino) else {
                    continue;
                };
                let child = path.join(name);
                paths.insert(child.clone(), *ino);
                if inode.kind == Kind::Dir && seen.insert(*ino) {
                    dirs.push((child, *ino));
                }
            }
        }
        paths
    }
}
