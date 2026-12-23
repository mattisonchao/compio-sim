//! Metadata: stat and permissions.

use std::ffi::CStr;
use std::io;
use std::path::Path;

use compio::driver::op::Stat;

use super::{Fs, GID, Kind, UID};
use crate::world::errno;

/// The block size of the simulated file system, as ext4's.
const BLOCK: usize = 4096;
/// The longest symlink target ext4 keeps in the inode, plus one.
const FAST_SYMLINK: u64 = 60;

impl Fs {
    pub(crate) fn stat_ino(&self, ino: u64) -> Stat {
        let inode = &self.inodes[&ino];
        let size = match inode.kind {
            Kind::File => inode.data.len() as u64,
            Kind::Dir => 4096,
            Kind::Symlink => inode.target.as_os_str().len() as u64,
            Kind::Socket => 0,
        };
        let nlink = self.entries.values().filter(|i| **i == ino).count();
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
        // file's holes take none, and a short symlink, kept in its inode,
        // none either.
        let blocks = match inode.kind {
            Kind::File => inode.data.blocks(BLOCK) as u64,
            Kind::Symlink if size < FAST_SYMLINK => 0,
            _ => size.div_ceil(BLOCK as u64),
        };
        stat.st_blocks = (blocks * (BLOCK as u64 / 512)) as _;
        stat.st_mtime = inode.mtime.as_secs() as _;
        stat.st_mtime_nsec = inode.mtime.subsec_nanos() as _;
        stat.st_atime = stat.st_mtime;
        stat.st_atime_nsec = stat.st_mtime_nsec;
        stat.st_ctime = inode.ctime.as_secs() as _;
        stat.st_ctime_nsec = inode.ctime.subsec_nanos() as _;
        stat
    }

    pub(crate) fn path_stat(&self, base: &Path, path: &CStr, follow: bool) -> io::Result<Stat> {
        let path = self.resolve_path(base, path, follow)?;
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
