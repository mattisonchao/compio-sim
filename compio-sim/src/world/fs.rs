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

use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::path::{Path, PathBuf};
use std::task::Waker;
use std::time::Duration;

use compio::driver::sim::{LockKind, SimHandle};

use self::image::STANDARD_DIRS;
use self::namespace::{Change, ChangeOp, Tree};
use self::path::{absolute, parent};
use super::errno;

mod dir;
mod faults;
mod file;
mod image;
mod meta;
mod namespace;
mod path;

pub use self::image::{DiskImage, ImageEntry};

/// The user and group every simulated file belongs to, and that a simulated
/// process runs as (`getuid`, `getgid`). Not root, so that permission bits
/// are enforced.
pub(crate) const UID: u32 = 1000;
pub(crate) const GID: u32 = 1000;
/// The file mode creation mask a process starts with, as on Linux.
pub(crate) const DEFAULT_UMASK: u32 = 0o022;
const MAX_SYMLINKS: usize = 40;
/// The largest offset Linux takes: `loff_t` is signed.
const MAX_OFFSET: u64 = i64::MAX.unsigned_abs();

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
    // The modified time as of the last sync of the data: what a power loss
    // that keeps none of the later changes leaves.
    durable_mtime: Duration,
    // The creation time, given as `st_ctime`: compio reads it as such
    // (`Metadata::created`), the birth time its statx gives on Linux.
    ctime: Duration,
    locks: Vec<(SimHandle, LockKind)>,
    lock_waiters: Vec<Waker>,
    // Byte ranges with a latent error: reads fail until they are rewritten.
    bad: Vec<(usize, usize)>,
    // Open handles: an inode with no name and no handle is freed.
    opens: u32,
    // Which inode this is among those that had its number: a freed number
    // goes to a new inode, and a handle of the old one must not reach it.
    generation: u64,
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
            durable_mtime: now,
            ctime: now,
            locks: Vec::new(),
            lock_waiters: Vec::new(),
            bad: Vec::new(),
            opens: 0,
            generation: 0,
        }
    }

    fn push_dirty(&mut self, dirty: Dirty) {
        self.dirty.push((self.dirty_seq, dirty));
        self.dirty_seq += 1;
    }

    /// A write or truncate by the simulated user, who is not root, drops
    /// the file's privileges, as Linux's `file_remove_privs`: setuid always,
    /// and setgid when group execute is set (without it, setgid marks
    /// mandatory locking and stays).
    fn drop_privileges(&mut self) {
        self.mode &= !0o4000;
        if self.mode & 0o010 != 0 {
            self.mode &= !0o2000;
        }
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

    /// Make the dirty changes numbered below `upto` durable, in order.
    fn persist_before(&mut self, upto: u64) {
        let split = self.dirty.partition_point(|(seq, _)| *seq < upto);
        for (_, dirty) in self.dirty.drain(..split) {
            match dirty {
                Dirty::Write { offset, data } => {
                    let end = offset + data.len();
                    if self.durable.len() < end {
                        self.durable.resize(end, 0);
                    }
                    self.durable[offset..end].copy_from_slice(&data);
                }
                Dirty::SetLen(len) => self.durable.resize(len, 0),
            }
        }
    }

    fn wake_lock_waiters(&mut self) {
        for w in self.lock_waiters.drain(..) {
            w.wake();
        }
    }
}

/// An open file or directory.
#[derive(Debug, Clone)]
pub(crate) struct OpenFile {
    ino: u64,
    generation: u64,
    path: PathBuf,
    read: bool,
    write: bool,
    append: bool,
    sync: WriteSync,
    // The status flags Linux keeps from the open, and `F_SETFL` changes
    // (see [`OpenFile::status_flags`]); the access mode aside.
    status: i32,
}

/// What a write makes durable before it returns, from `O_DSYNC` or `O_SYNC`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WriteSync {
    /// Nothing: the write waits for a sync.
    Off,
    /// As `fdatasync` after it: the data and the size.
    Data,
    /// As `fsync` after it: the metadata too.
    All,
}

/// The open flags Linux keeps as a file's status flags, which `F_GETFL`
/// reports (with `O_TMPFILE` for an unnamed file); `O_CREAT`, `O_EXCL`,
/// `O_TRUNC`, `O_NOCTTY` and `O_CLOEXEC` act at the open only.
pub(super) const KEPT_FLAGS: i32 = libc::O_APPEND
    | libc::O_NONBLOCK
    | libc::O_DIRECT
    | libc::O_NOATIME
    | libc::O_NOFOLLOW
    | libc::O_DIRECTORY
    | libc::O_SYNC
    | libc::O_DSYNC
    | libc::O_ASYNC
    | libc::O_TMPFILE;

/// The status flags `F_SETFL` changes on a regular file, as Linux does on
/// ext4 (`O_ASYNC` needs a driver that signals, which a file has not).
const SETTABLE_FLAGS: i32 = libc::O_APPEND | libc::O_DIRECT | libc::O_NOATIME | libc::O_NONBLOCK;

/// The kernel's `O_LARGEFILE`, which it sets on every file a 64-bit program
/// opens and `F_GETFL` reports. glibc's constant is 0 there.
#[cfg(target_arch = "aarch64")]
const KERNEL_O_LARGEFILE: i32 = 0o400_000;
#[cfg(not(target_arch = "aarch64"))]
const KERNEL_O_LARGEFILE: i32 = 0o100_000;

impl OpenFile {
    /// What `fcntl(F_GETFL)` reports for the file, as on Linux: its access
    /// mode, the status flags it keeps from the open or `F_SETFL` set, and
    /// `O_LARGEFILE`.
    pub(crate) fn status_flags(&self) -> i32 {
        let access = match (self.read, self.write) {
            (true, true) => libc::O_RDWR,
            (false, true) => libc::O_WRONLY,
            _ => libc::O_RDONLY,
        };
        access | self.status | KERNEL_O_LARGEFILE
    }

    /// `fcntl(F_SETFL, flags)`: as on Linux, only `O_APPEND`, `O_DIRECT`,
    /// `O_NOATIME` and `O_NONBLOCK` change, and writes append from now on
    /// as `O_APPEND` says.
    pub(crate) fn set_status_flags(&mut self, flags: i32) {
        self.status = (self.status & !SETTABLE_FLAGS) | (flags & SETTABLE_FLAGS);
        self.append = self.status & libc::O_APPEND != 0;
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
    durable: Tree,
    pending: Vec<Change>,
    inodes: BTreeMap<u64, Inode>,
    next_ino: u64,
    // Numbers of freed inodes, handed out again lowest first, as ext4's
    // bitmap search reuses them, before any fresh number.
    free_inos: BTreeSet<u64>,
    // The generation the next inode takes; it only grows, boots included.
    next_generation: u64,
    sector: usize,
    rename_ordering: RenameOrdering,
    // The time of the op being run, for the times it leaves on inodes.
    now: Duration,
    // The file mode creation mask of the process the op runs for.
    umask: u32,
}

impl Fs {
    /// A new file system, its standard directories made at `now`.
    pub(crate) fn new(now: Duration) -> Self {
        let mut fs = Self {
            entries: BTreeMap::new(),
            durable: Tree::new(),
            pending: Vec::new(),
            inodes: BTreeMap::new(),
            next_ino: 1,
            free_inos: BTreeSet::new(),
            next_generation: 1,
            sector: 512,
            rename_ordering: RenameOrdering::Strict,
            now,
            umask: DEFAULT_UMASK,
        };
        let mut image = DiskImage::default();
        image
            .entries
            .insert(PathBuf::from("/"), ImageEntry::Dir { mode: 0o755 });
        for dir in STANDARD_DIRS {
            image
                .entries
                .insert(PathBuf::from(dir), ImageEntry::Dir { mode: 0o1777 });
        }
        // The host's temporary directory exists too, for code that makes its
        // files there. Its directories take inode numbers of their own (see
        // `boot`), so every other number is the same on every host.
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

    /// Set the time the next op leaves on the inodes it changes.
    pub(crate) fn set_now(&mut self, now: Duration) {
        self.now = now;
    }

    /// Set the mask the next op clears from the modes of what it creates.
    pub(crate) fn set_umask(&mut self, umask: u32) {
        self.umask = umask;
    }

    fn new_inode(&mut self, kind: Kind, mode: u32, now: Duration) -> u64 {
        let ino = self.free_inos.pop_first().unwrap_or_else(|| {
            self.next_ino += 1;
            self.next_ino
        });
        self.insert_inode(ino, Inode::new(kind, mode, now));
        ino
    }

    /// Add `inode` under `ino`, as a generation of its own.
    fn insert_inode(&mut self, ino: u64, mut inode: Inode) {
        inode.generation = self.next_generation;
        self.next_generation += 1;
        self.inodes.insert(ino, inode);
    }

    /// The inode `file` was opened on, or `None` once it is freed, though
    /// its number may name a newer inode by now. An op that outlives its
    /// handle (a cancelled write that lands, after a kill or a close of the
    /// fd) reaches the file through this.
    fn inode_of(&self, file: &OpenFile) -> Option<&Inode> {
        self.inodes
            .get(&file.ino)
            .filter(|inode| inode.generation == file.generation)
    }

    fn inode_of_mut(&mut self, file: &OpenFile) -> Option<&mut Inode> {
        self.inodes
            .get_mut(&file.ino)
            .filter(|inode| inode.generation == file.generation)
    }

    /// The number of the inode a live handle names. The driver resolves the
    /// handle on every poll of an op, so its inode is the one it opened.
    pub(crate) fn live_ino(&self, file: &OpenFile) -> u64 {
        assert!(
            self.inode_of(file).is_some(),
            "the handle of {} names a freed inode",
            file.path.display()
        );
        file.ino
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
                    let dir = self.entries[&parent(&cur)];
                    let name = c.as_os_str().to_os_string();
                    self.entries.insert(cur.clone(), ino);
                    self.durable.entry(dir).or_default().insert(name, ino);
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
        let inode = self
            .inode_of_mut(file)
            .expect("a lock is taken through a live handle");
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
        let inode = self
            .inode_of_mut(file)
            .expect("a lock is dropped through a live handle");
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
