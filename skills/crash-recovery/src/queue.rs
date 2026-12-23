//! The queue: one file of framed records.
//!
//! Three rules keep acknowledged records through a power loss:
//!
//! 1. Sync before acknowledging. A write sits in the page cache until it
//!    is synced; a power loss before that loses it, or tears it.
//! 2. Recover a torn tail. Each record carries its length and a checksum,
//!    so `open` keeps the records up to the first broken one and cuts the
//!    rest.
//! 3. Sync the directory. A new file's name is an entry in its directory,
//!    and that entry is not durable until the directory is synced: a power
//!    loss can take the whole file, every synced record in it included.

use std::io;
use std::path::Path;

use compio::BufResult;
use compio::fs::{File, OpenOptions};
use compio::io::{AsyncReadAtExt, AsyncWriteAtExt};

/// A queue in one file, durable record by record.
pub struct Queue {
    file: File,
    // The length of the file that holds whole, synced records.
    len: u64,
}

impl Queue {
    /// Opens the queue in `dir`, creating both if needed, and returns it
    /// with the records it recovered, oldest first.
    pub async fn open(dir: &Path) -> io::Result<(Self, Vec<Vec<u8>>)> {
        Self::open_with(dir, true).await
    }

    /// [`Queue::open`] without rule 3, the mistake the skill shows: the
    /// queue's records are synced, but its file's name may not survive a
    /// power loss. Don't use it.
    pub async fn open_without_syncing_the_directory(
        dir: &Path,
    ) -> io::Result<(Self, Vec<Vec<u8>>)> {
        Self::open_with(dir, false).await
    }

    async fn open_with(dir: &Path, sync_directories: bool) -> io::Result<(Self, Vec<Vec<u8>>)> {
        compio::fs::create_dir_all(dir).await?;
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .open(dir.join("queue"))
            .await?;
        if sync_directories {
            // Rule 3: the file's name lives in `dir`, and `dir`'s in its
            // parent.
            File::open(dir).await?.sync_all().await?;
            if let Some(parent) = dir.parent() {
                File::open(parent).await?.sync_all().await?;
            }
        }
        let BufResult(read, data) = file.read_to_end_at(Vec::new(), 0).await;
        read?;
        // Rule 2: keep the whole records, cut a torn tail.
        let (records, len) = parse(&data);
        if len < data.len() as u64 {
            file.set_len(len).await?;
            file.sync_all().await?;
        }
        Ok((Self { file, len }, records))
    }

    /// Appends `payload`. Once this returns `Ok`, the record survives a
    /// power loss; after an error, it may or may not.
    pub async fn append(&mut self, payload: &[u8]) -> io::Result<()> {
        let record = frame(payload);
        let end = self.len + record.len() as u64;
        let BufResult(written, _) = self.file.write_all_at(record, self.len).await;
        written?;
        // Rule 1: not durable, and so not to be acknowledged, until synced.
        if let Err(e) = self.file.sync_data().await {
            // A failed sync may have dropped the write: cut back to the
            // records known to be on the disk.
            let _ = self.file.set_len(self.len).await;
            return Err(e);
        }
        self.len = end;
        Ok(())
    }
}

/// FNV-1a: enough to tell a torn record from a whole one.
fn checksum(data: &[u8]) -> u32 {
    data.iter().fold(0x811c_9dc5, |hash, byte| {
        (hash ^ u32::from(*byte)).wrapping_mul(0x0100_0193)
    })
}

/// `length | checksum | payload`, the lengths little-endian.
fn frame(payload: &[u8]) -> Vec<u8> {
    let length = u32::try_from(payload.len()).expect("a record fits in 4 GiB");
    let mut record = length.to_le_bytes().to_vec();
    record.extend_from_slice(&checksum(payload).to_le_bytes());
    record.extend_from_slice(payload);
    record
}

/// The whole records at the start of `data`, and the bytes they take.
fn parse(data: &[u8]) -> (Vec<Vec<u8>>, u64) {
    let (mut records, mut at) = (Vec::new(), 0);
    while let Some(header) = data.get(at..at + 8) {
        let length = u32::from_le_bytes(header[..4].try_into().expect("4 bytes")) as usize;
        let sum = u32::from_le_bytes(header[4..].try_into().expect("4 bytes"));
        match data.get(at + 8..at + 8 + length) {
            Some(payload) if checksum(payload) == sum => records.push(payload.to_vec()),
            _ => break,
        }
        at += 8 + length;
    }
    (records, at as u64)
}
