//! The simulated file system of one machine's disk.
//!
//! Each file has durable content and a page cache: the writes and size changes
//! made since its last sync, in order. Each directory change (create, link,
//! rename, unlink) is pending until the directory it touches is fsynced; a
//! rename needs both parents. Readers always see the live state.
//!
//! On a power loss every pending write, independently and from the seed, is
//! lost, kept, or torn by sector; the pending directory changes are kept as a
//! prefix in order, possibly empty; and a file whose size grew may keep the
//! grown size with a zero tail.
//!
//! With [`RenameOrdering::Lenient`], a rename that replaces an existing file
//! also orders the moved file's unsynced changes made before it: a power loss
//! that keeps the rename keeps those changes whole, as ext4 does in its
//! default `data=ordered` mode with `auto_da_alloc`.

use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};
use std::task::Waker;
use std::time::Duration;

use compio::driver::sim::{LockKind, SimHandle};

use self::path::{absolute, parent};
use super::errno;

mod dir;
mod faults;
mod file;
mod image;
mod meta;
mod path;

pub use self::image::{DiskImage, ImageEntry};

/// The user and group every simulated file belongs to. Not root, so that
/// permission bits are enforced.
const UID: u32 = 1000;
const GID: u32 = 1000;
const UMASK: u32 = 0o022;
const MAX_SYMLINKS: usize = 40;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kind {
    File,
    Dir,
    Symlink,
    Socket,
}

impl Kind {
    fn mode_bits(self) -> u32 {
        match self {
            Kind::File => libc::S_IFREG,
            Kind::Dir => libc::S_IFDIR,
            Kind::Symlink => libc::S_IFLNK,
            Kind::Socket => libc::S_IFSOCK,
        }
    }
}

/// How a rename that replaces an existing file is ordered against the moved
/// file's unsynced writes, as [`Disk::set_rename_ordering`] sets.
///
/// [`Disk::set_rename_ordering`]: crate::fs::Disk::set_rename_ordering
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum RenameOrdering {
    /// The rename and the file's writes reach the disk independently: after
    /// a power loss the new name may hold a file whose unsynced writes were
    /// lost or torn. This is all POSIX promises, and the default.
    #[default]
    Strict,
    /// A rename over an existing file reaches the disk only after the moved
    /// file's writes and size changes made before it: after a power loss
    /// that keeps the rename, the name holds the whole new content. This is
    /// ext4 with its default `data=ordered` and `auto_da_alloc` mount
    /// options, which detect the replace-via-rename pattern. A rename to a
    /// name that does not exist yet is not ordered, as on ext4, and the
    /// rename itself is still durable only once both directories are synced.
    Lenient,
}

/// A change to file content not yet synced.
#[derive(Debug, Clone)]
enum Dirty {
    Write { offset: usize, data: Vec<u8> },
    SetLen(usize),
}

#[derive(Debug)]
struct Inode {
    kind: Kind,
    mode: u32,
    durable_mode: u32,
    data: Vec<u8>,
    durable: Vec<u8>,
    // Unsynced changes in order, each with its number from `dirty_seq`.
    dirty: Vec<(u64, Dirty)>,
    dirty_seq: u64,
    target: PathBuf,
    mtime: Duration,
    ctime: Duration,
    locks: Vec<(SimHandle, LockKind)>,
    lock_waiters: Vec<Waker>,
    // Byte ranges with a latent error: reads fail until they are rewritten.
    bad: Vec<(usize, usize)>,
}

impl Inode {
    fn new(kind: Kind, mode: u32, now: Duration) -> Self {
        Self {
            kind,
            mode,
            durable_mode: mode,
            data: Vec::new(),
            durable: Vec::new(),
            dirty: Vec::new(),
            dirty_seq: 0,
            target: PathBuf::new(),
            mtime: now,
            ctime: now,
            locks: Vec::new(),
            lock_waiters: Vec::new(),
            bad: Vec::new(),
        }
    }

    fn push_dirty(&mut self, dirty: Dirty) {
        self.dirty.push((self.dirty_seq, dirty));
        self.dirty_seq += 1;
    }

    /// Cut or extend the file to `len`. A latent error past the new end goes
    /// with the bytes it was on.
    fn set_len(&mut self, len: usize) {
        self.data.resize(len, 0);
        self.bad = std::mem::take(&mut self.bad)
            .into_iter()
            .map(|(s, e)| (s, e.min(len)))
            .filter(|(s, e)| s < e)
            .collect();
        self.push_dirty(Dirty::SetLen(len));
    }

    fn wake_lock_waiters(&mut self) {
        for w in self.lock_waiters.drain(..) {
            w.wake();
        }
    }
}

/// A directory change waiting for its directories to be synced.
#[derive(Debug, Clone)]
struct Change {
    op: ChangeOp,
    // Directories whose fsync the change still waits for.
    waiting: Vec<PathBuf>,
    // A lenient rename over an existing file: the moved inode, and the number
    // below which its dirty changes are durable whenever this change is.
    ordered: Option<(u64, u64)>,
}

#[derive(Debug, Clone)]
enum ChangeOp {
    Add { path: PathBuf, ino: u64 },
    Remove { path: PathBuf },
    Rename { from: PathBuf, to: PathBuf },
}

/// An open file or directory.
#[derive(Debug, Clone)]
pub(crate) struct OpenFile {
    ino: u64,
    path: PathBuf,
    read: bool,
    write: bool,
    append: bool,
}

impl OpenFile {
    pub(crate) fn ino(&self) -> u64 {
        self.ino
    }

    /// The path the file was opened at.
    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    /// The path a relative path is resolved against, when this handle is a
    /// directory.
    pub(crate) fn dir_path(&self) -> io::Result<PathBuf> {
        Ok(self.path.clone())
    }
}

/// The file system of one disk.
pub(crate) struct Fs {
    /// The live namespace.
    entries: BTreeMap<PathBuf, u64>,
    /// The durable namespace.
    durable: BTreeMap<PathBuf, u64>,
    pending: Vec<Change>,
    inodes: BTreeMap<u64, Inode>,
    next_ino: u64,
    sector: usize,
    rename_ordering: RenameOrdering,
}

/// Apply a directory change to a namespace.
fn apply(entries: &mut BTreeMap<PathBuf, u64>, op: &ChangeOp) {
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
            entries.retain(|p, _| !p.starts_with(to) || p == to);
            entries.insert(to.clone(), ino);
            let moved: Vec<_> = entries
                .keys()
                .filter(|p| p.starts_with(from) && *p != from)
                .cloned()
                .collect();
            for child in moved {
                let ino = entries.remove(&child).expect("child");
                entries.insert(to.join(child.strip_prefix(from).expect("child")), ino);
            }
        }
    }
}

impl Fs {
    pub(crate) fn new() -> Self {
        let mut fs = Self {
            entries: BTreeMap::new(),
            durable: BTreeMap::new(),
            pending: Vec::new(),
            inodes: BTreeMap::new(),
            next_ino: 1,
            sector: 512,
            rename_ordering: RenameOrdering::Strict,
        };
        let mut image = DiskImage::default();
        image
            .entries
            .insert(PathBuf::from("/"), ImageEntry::Dir { mode: 0o755 });
        for dir in ["/tmp", "/var", "/var/tmp"] {
            image
                .entries
                .insert(PathBuf::from(dir), ImageEntry::Dir { mode: 0o1777 });
        }
        let mut cur = PathBuf::from("/");
        for c in std::env::temp_dir().components().skip(1) {
            cur.push(c);
            image
                .entries
                .entry(cur.clone())
                .or_insert(ImageEntry::Dir { mode: 0o755 });
        }
        fs.boot(&image);
        fs
    }

    fn new_inode(&mut self, kind: Kind, mode: u32, now: Duration) -> u64 {
        self.next_ino += 1;
        self.inodes
            .insert(self.next_ino, Inode::new(kind, mode, now));
        self.next_ino
    }

    /// Record a directory change: apply it to the live namespace and queue it
    /// for the durable one until `dirs` are synced.
    fn change(&mut self, op: ChangeOp) {
        self.change_ordered(op, None);
    }

    /// Record a directory change that, when it is durable, makes the dirty
    /// changes `ordered` names durable too.
    fn change_ordered(&mut self, op: ChangeOp, ordered: Option<(u64, u64)>) {
        let mut waiting = match &op {
            ChangeOp::Add { path, .. } | ChangeOp::Remove { path } => vec![parent(path)],
            ChangeOp::Rename { from, to } => vec![parent(from), parent(to)],
        };
        waiting.dedup();
        apply(&mut self.entries, &op);
        self.pending.push(Change {
            op,
            waiting,
            ordered,
        });
    }

    /// Make the changes of directory `dir` durable.
    fn sync_dir(&mut self, dir: &Path) {
        for change in &mut self.pending {
            change.waiting.retain(|d| d != dir);
        }
        // Changes apply in order; one still waiting holds back nothing else,
        // as each touches its own entries.
        let mut rest = Vec::new();
        for change in std::mem::take(&mut self.pending) {
            if change.waiting.is_empty() {
                apply(&mut self.durable, &change.op);
            } else {
                rest.push(change);
            }
        }
        self.pending = rest;
    }

    /// Create a directory and its missing parents, durable at once. For test
    /// setup.
    pub(crate) fn create_dir_all(&mut self, path: &Path, now: Duration) -> io::Result<()> {
        let path = absolute(Path::new("/"), path);
        let mut cur = PathBuf::from("/");
        for c in path.components().skip(1) {
            cur.push(c);
            match self.lookup(&cur).map(|ino| self.inodes[&ino].kind) {
                Some(Kind::Dir) => {}
                Some(_) => return Err(errno(libc::ENOTDIR)),
                None => {
                    let ino = self.new_inode(Kind::Dir, 0o755, now);
                    self.entries.insert(cur.clone(), ino);
                    self.durable.insert(cur.clone(), ino);
                }
            }
        }
        Ok(())
    }

    /// Take or convert the lock of handle `h`. `Ok(false)` on a conflict.
    pub(crate) fn lock(
        &mut self,
        h: SimHandle,
        file: &OpenFile,
        kind: LockKind,
        waker: Option<&Waker>,
    ) -> bool {
        let inode = self.inodes.get_mut(&file.ino).expect("inode");
        let conflict = inode
            .locks
            .iter()
            .any(|(o, k)| *o != h && (kind == LockKind::Exclusive || *k == LockKind::Exclusive));
        if conflict {
            if let Some(w) = waker {
                inode.lock_waiters.push(w.clone());
            }
            return false;
        }
        inode.locks.retain(|(o, _)| *o != h);
        inode.locks.push((h, kind));
        // A conversion to shared may let others in.
        inode.wake_lock_waiters();
        true
    }

    pub(crate) fn unlock(&mut self, h: SimHandle, file: &OpenFile) {
        let inode = self.inodes.get_mut(&file.ino).expect("inode");
        inode.locks.retain(|(o, _)| *o != h);
        inode.wake_lock_waiters();
    }

    /// How a rename over an existing file is ordered against the moved
    /// file's unsynced changes.
    pub(crate) fn rename_ordering(&self) -> RenameOrdering {
        self.rename_ordering
    }

    pub(crate) fn set_rename_ordering(&mut self, ordering: RenameOrdering) {
        self.rename_ordering = ordering;
    }
}
