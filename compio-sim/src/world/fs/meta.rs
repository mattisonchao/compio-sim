//! Metadata: stat and permissions.

use std::ffi::CStr;
use std::io;
use std::path::Path;

use compio::driver::op::Stat;

use super::path::{joined, trailing_slash};
use super::{Fs, GID, Kind, OpenFile, UID};
use crate::world::errno;

/// The block size of the simulated file system, as ext4's.
const BLOCK: u64 = 4096;
/// The longest symlink target ext4 keeps in the inode, plus one.
const FAST_SYMLINK: u64 = 60;

impl Fs {
    /// The `stat` of the file a live handle names.
    pub(crate) fn stat_of(&self, file: &OpenFile) -> Stat {
        self.stat_ino(self.live_ino(file))
    }

    pub(crate) fn stat_ino(&self, ino: u64) -> Stat {
        let inode = &self.inodes[&ino];
        let size = match inode.kind {
            Kind::File => inode.data.len() as u64,
            // As ext4: a directory takes a block, and none once it is removed.
            Kind::Dir if self.entries.values().any(|i| *i == ino) => 4096,
            Kind::Dir => 0,
            Kind::Symlink => inode.target.as_os_str().len() as u64,
            Kind::Socket => 0,
        };
        let nlink = match inode.kind {
            // As Linux: a directory's `.` and its parent's entry, and each
            // subdirectory's `..`; none once it is removed.
            Kind::Dir => self
                .entries
                .iter()
                .find(|(_, i)| **i == ino)
                .map_or(0, |(dir, _)| {
                    2 + self
                        .entries
                        .iter()
                        .filter(|(p, i)| {
                            p.parent() == Some(dir.as_path())
                                && *p != dir
                                && self.inodes[*i].kind == Kind::Dir
                        })
                        .count()
                }),
            _ => self.entries.values().filter(|i| **i == ino).count(),
        };
        let mut stat = zeroed_stat();
        stat.st_dev = 1;
        stat.st_ino = ino as _;
        stat.st_mode = inode.kind.mode_bits() | inode.mode;
        stat.st_nlink = nlink as _;
        stat.st_uid = UID;
        stat.st_gid = GID;
        stat.st_size = size as _;
        stat.st_blksize = BLOCK as _;
        // As on ext4: whole 4096-byte blocks, counted in 512-byte units. A
        // short symlink, kept in its inode, takes none.
        let blocks = match inode.kind {
            Kind::Symlink if size < FAST_SYMLINK => 0,
            _ => size.div_ceil(BLOCK),
        };
        stat.st_blocks = (blocks * (BLOCK / 512)) as _;
        stat.st_mtime = inode.mtime.as_secs() as _;
        stat.st_mtime_nsec = inode.mtime.subsec_nanos() as _;
        stat.st_atime = stat.st_mtime;
        stat.st_atime_nsec = stat.st_mtime_nsec;
        stat.st_ctime = inode.ctime.as_secs() as _;
        stat.st_ctime_nsec = inode.ctime.subsec_nanos() as _;
        stat
    }

    /// compio stats a path with `AT_EMPTY_PATH`, so an empty path is the
    /// directory `base` itself, as on Linux.
    pub(crate) fn path_stat(&self, base: &Path, path: &CStr, follow: bool) -> io::Result<Stat> {
        let path = if path.is_empty() {
            self.resolve(&joined(base, Path::new("")), true)?
        } else {
            // A trailing slash follows a last symlink, even for lstat.
            self.resolve_path(base, path, follow || trailing_slash(path))?
        };
        let ino = self.lookup(&path).ok_or_else(|| errno(libc::ENOENT))?;
        Ok(self.stat_ino(ino))
    }

    pub(crate) fn set_permissions(
        &mut self,
        base: &Path,
        path: &CStr,
        mode: u32,
    ) -> io::Result<()> {
        let path = self.resolve_path(base, path, true)?;
        let ino = self.lookup(&path).ok_or_else(|| errno(libc::ENOENT))?;
        self.set_mode(ino, mode);
        Ok(())
    }

    /// `fchmod` on the file a live handle names.
    pub(crate) fn set_mode_of(&mut self, file: &OpenFile, mode: u32) {
        let ino = self.live_ino(file);
        self.set_mode(ino, mode);
    }

    pub(crate) fn set_mode(&mut self, ino: u64, mode: u32) {
        if let Some(inode) = self.inodes.get_mut(&ino) {
            inode.mode = mode & 0o7777;
        }
    }
}

#[allow(unsafe_code)]
fn zeroed_stat() -> Stat {
    // SAFETY: `struct stat` is plain old data; all zeroes is a valid value.
    unsafe { std::mem::zeroed() }
}
