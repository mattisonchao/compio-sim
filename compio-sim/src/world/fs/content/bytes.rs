//! The bytes of one extent, in chunks that copies of the content share
//! until one of them writes there.

use std::fmt;
use std::rc::Rc;

/// The size of a chunk. A write to bytes that another copy shares copies
/// the chunks it touches, no more.
const CHUNK: usize = 64 * 1024;

/// A run of bytes, held in chunks of [`CHUNK`] bytes but the last. A
/// clone shares every chunk: the live and durable content of a file hold
/// the same bytes once, and each copies a chunk only when it changes it.
#[derive(Clone, Default)]
pub(super) struct Bytes {
    len: usize,
    chunks: Vec<Rc<Vec<u8>>>,
}

impl Bytes {
    pub(super) fn from_vec(data: Vec<u8>) -> Self {
        let mut bytes = Self::default();
        bytes.extend(&data);
        bytes
    }

    pub(super) fn len(&self) -> usize {
        self.len
    }

    #[cfg(test)]
    pub(super) fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Copies the bytes from `at` on into all of `out`.
    pub(super) fn copy_to(&self, at: usize, out: &mut [u8]) {
        let mut done = 0;
        while done < out.len() {
            let pos = at + done;
            let chunk = &self.chunks[pos / CHUNK];
            let from = pos % CHUNK;
            let n = (chunk.len() - from).min(out.len() - done);
            out[done..done + n].copy_from_slice(&chunk[from..from + n]);
            done += n;
        }
    }

    /// Overwrites the bytes from `at` with `data`, which ends within them.
    pub(super) fn write_at(&mut self, at: usize, data: &[u8]) {
        let mut done = 0;
        while done < data.len() {
            let pos = at + done;
            let chunk = Rc::make_mut(&mut self.chunks[pos / CHUNK]);
            let from = pos % CHUNK;
            let n = (chunk.len() - from).min(data.len() - done);
            chunk[from..from + n].copy_from_slice(&data[done..done + n]);
            done += n;
        }
    }

    /// Overwrites the bytes from `at` with those of `other`, which end
    /// within them.
    pub(super) fn write_bytes_at(&mut self, at: usize, other: &Bytes) {
        let mut pos = at;
        for chunk in &other.chunks {
            self.write_at(pos, chunk);
            pos += chunk.len();
        }
    }

    /// Appends `data`.
    fn extend(&mut self, mut data: &[u8]) {
        while !data.is_empty() {
            let room = match self.chunks.last() {
                Some(last) if last.len() < CHUNK => CHUNK - last.len(),
                _ => {
                    self.chunks.push(Rc::new(Vec::new()));
                    CHUNK
                }
            };
            let n = room.min(data.len());
            let last = self.chunks.last_mut().expect("a chunk to append to");
            Rc::make_mut(last).extend_from_slice(&data[..n]);
            self.len += n;
            data = &data[n..];
        }
    }

    /// Grows to `len` bytes, the new ones zero.
    pub(super) fn grow(&mut self, len: usize) {
        while self.len < len {
            let room = match self.chunks.last() {
                Some(last) if last.len() < CHUNK => CHUNK - last.len(),
                _ => {
                    self.chunks.push(Rc::new(Vec::new()));
                    CHUNK
                }
            };
            let n = room.min(len - self.len);
            let last = self.chunks.last_mut().expect("a chunk to grow");
            let last = Rc::make_mut(last);
            last.resize(last.len() + n, 0);
            self.len += n;
        }
    }

    /// Keeps the first `len` bytes.
    pub(super) fn truncate(&mut self, len: usize) {
        if len >= self.len {
            return;
        }
        self.chunks.truncate(len.div_ceil(CHUNK));
        if let Some(last) = self.chunks.last_mut() {
            let keep = len - (len.div_ceil(CHUNK) - 1) * CHUNK;
            if last.len() > keep {
                Rc::make_mut(last).truncate(keep);
            }
        }
        self.len = len;
    }
}

impl PartialEq for Bytes {
    fn eq(&self, other: &Self) -> bool {
        // Bytes of one length are chunked alike.
        self.len == other.len
            && self
                .chunks
                .iter()
                .zip(&other.chunks)
                .all(|(a, b)| Rc::ptr_eq(a, b) || a == b)
    }
}

impl Eq for Bytes {}

impl fmt::Debug for Bytes {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Bytes")
            .field("len", &self.len)
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests;
