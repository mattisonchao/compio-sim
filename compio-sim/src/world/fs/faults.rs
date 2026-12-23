//! Power loss and the other disk faults: latent errors, failed syncs and the space files use.

use std::collections::BTreeSet;
use std::path::Path;

use super::file::write_start;
use super::namespace::tree_of;
use super::{Change, Dirty, Fs, Inode, Kind, OpenFile};

impl Fs {
    /// Lose power. `draw` is the seeded random stream.
    pub(crate) fn power_loss(&mut self, mut draw: impl FnMut() -> u64) {
        let sector = self.sector;
        // Draw the fate of each file's unsynced changes, then of the pending
        // directory changes, which survive as a prefix, possibly empty.
        let mut fates: Vec<Fate> = self
            .inodes
            .values()
            .map(|inode| Fate::draw(inode, sector, &mut draw))
            .collect();
        let keep = (draw() % (self.pending.len() as u64 + 1)) as usize;
        let kept: Vec<Change> = self.pending.drain(..).take(keep).collect();
        // A lenient rename that survives keeps the changes ordered before it.
        for change in &kept {
            if let Some((ino, upto)) = change.ordered
                && let Some(index) = self.inodes.keys().position(|i| *i == ino)
            {
                fates[index].forced = fates[index].forced.max(upto);
            }
        }
        for (inode, fate) in self.inodes.values_mut().zip(fates) {
            fate.apply(inode, sector);
            inode.mode = inode.durable_mode;
            inode.locks.clear();
            inode.wake_lock_waiters();
        }
        for change in &kept {
            change.op.apply(&mut self.durable);
        }
        // A name whose directory did not reach the disk is lost with it.
        self.entries = self.durable_paths();
        self.durable = tree_of(&self.entries);
        self.collect();
    }

    /// As [`mark_bad`](Self::mark_bad), on the file a live handle names.
    pub(crate) fn mark_bad_of(&mut self, file: &OpenFile, offset: u64, len: u64) {
        let ino = self.live_ino(file);
        self.mark_bad(ino, offset, len);
    }

    /// Give `len` bytes of `file` from `offset` a latent error: reads that
    /// touch them fail with `EIO` until they are written again.
    pub(crate) fn mark_bad(&mut self, ino: u64, offset: u64, len: u64) {
        if let Some(inode) = self.inodes.get_mut(&ino)
            && len > 0
        {
            // A range past the largest offset ends there.
            let start = usize::try_from(offset).unwrap_or(usize::MAX);
            let end = start.saturating_add(usize::try_from(len).unwrap_or(usize::MAX));
            inode.bad.push((start, end));
        }
    }

    /// An fsync that failed: the unsynced writes are dropped as if written,
    /// so the file reads its durable content again and a later sync has
    /// nothing to make durable.
    pub(crate) fn drop_dirty(&mut self, file: &OpenFile) {
        if let Some(inode) = self.inode_of_mut(file) {
            inode.data = inode.durable.clone();
            inode.dirty.clear();
        }
    }

    /// The bytes the regular files hold that have a name or an open handle.
    /// An unlinked file still waiting for its directory sync takes no space.
    pub(crate) fn used(&self) -> u64 {
        let named: BTreeSet<u64> = self.entries.values().copied().collect();
        self.inodes
            .iter()
            .filter(|(ino, i)| i.kind == Kind::File && (i.opens > 0 || named.contains(ino)))
            .map(|(_, i)| i.data.len() as u64)
            .sum()
    }

    /// How many bytes writing `len` at `offset` of `file` adds to it.
    pub(crate) fn growth(&self, file: &OpenFile, offset: u64, len: usize) -> u64 {
        let Some(inode) = self.inode_of(file) else {
            return 0;
        };
        // A write that can't go anywhere fails on its own, not for space.
        let Ok(start) = write_start(inode.data.len(), file.append, offset, len) else {
            return 0;
        };
        // Writing nothing doesn't grow a file, wherever it starts.
        if len == 0 {
            return 0;
        }
        (start + len).saturating_sub(inode.data.len()) as u64
    }

    /// The inode of the live file named `path`, if any.
    pub(crate) fn ino_of(&self, path: &Path) -> Option<u64> {
        self.entries.get(path).copied()
    }
}

/// What a power loss keeps of one file's unsynced changes.
struct Fate {
    // Per dirty change: for a size change whether it is kept, for a write
    // which of its sectors are.
    kept: Vec<Vec<bool>>,
    // Whether a grown size reached the disk where its data did not.
    grown: bool,
    // Dirty changes numbered below this are kept whole.
    forced: u64,
}

impl Fate {
    /// Draw what survives of `inode`'s unsynced changes.
    fn draw(inode: &Inode, sector: usize, draw: &mut impl FnMut() -> u64) -> Self {
        // The size on disk: writes past it are kept only if the grown size
        // reached the disk too.
        let mut size = inode.durable.len();
        let mut kept = Vec::with_capacity(inode.dirty.len());
        for (_, dirty) in &inode.dirty {
            kept.push(match dirty {
                Dirty::SetLen(len) => {
                    let keep = draw().is_multiple_of(2);
                    if keep {
                        size = *len;
                    }
                    vec![keep]
                }
                Dirty::Write { offset, data } => {
                    let first = offset / sector;
                    let last = (offset + data.len()).div_ceil(sector);
                    let sectors = last - first;
                    match draw() % 4 {
                        0 => vec![false; sectors],
                        1 => vec![true; sectors],
                        // Torn: a prefix of the sectors reached the disk.
                        2 => {
                            let n = (draw() % (sectors as u64 + 1)) as usize;
                            (0..sectors).map(|i| i < n).collect()
                        }
                        // Torn: any subset of the sectors.
                        _ => (0..sectors).map(|_| draw().is_multiple_of(2)).collect(),
                    }
                }
            });
        }
        let grown = inode.data.len() > size && draw().is_multiple_of(2);
        Self {
            kept,
            grown,
            forced: 0,
        }
    }

    /// Make what survives the durable and the live content of `inode`.
    fn apply(self, inode: &mut Inode, sector: usize) {
        let live_len = inode.data.len();
        let mut data = inode.durable.clone();
        let mut size = data.len();
        // The size reads saw after each change.
        let mut live = data.len();
        let dirty = std::mem::take(&mut inode.dirty);
        for ((seq, dirty), kept) in dirty.into_iter().zip(self.kept) {
            let forced = seq < self.forced;
            match dirty {
                Dirty::SetLen(len) => {
                    live = len;
                    if forced || kept[0] {
                        data.resize(len, 0);
                        size = len;
                    }
                }
                Dirty::Write {
                    offset,
                    data: bytes,
                } => {
                    let end = offset + bytes.len();
                    live = live.max(end);
                    let first = offset / sector;
                    for (i, kept) in kept.into_iter().enumerate() {
                        if !(forced || kept) {
                            continue;
                        }
                        let s = ((first + i) * sector).max(offset);
                        let e = ((first + i + 1) * sector).min(end);
                        if data.len() < e {
                            data.resize(e, 0);
                        }
                        data[s..e].copy_from_slice(&bytes[s - offset..e - offset]);
                    }
                    if forced {
                        size = live;
                    }
                }
            }
        }
        // A grown size reached the disk, or not; where its data did not, the
        // file reads zeros.
        if live_len > size && self.grown {
            size = live_len;
        }
        data.resize(size, 0);
        // With none of the later changes on disk, the modified time on disk is
        // the one from the last sync, as ext4 commits it with the size.
        if data == inode.durable {
            inode.mtime = inode.durable_mtime;
        }
        inode.data = data.clone();
        inode.durable = data;
    }
}
