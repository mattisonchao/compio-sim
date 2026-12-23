//! The bytes of a file, stored sparsely: the ranges written, with holes
//! between them that read as zeros.

use std::collections::BTreeMap;

use self::bytes::Bytes;

mod bytes;

/// The content of a file: its length, and the bytes written, as extents
/// that neither overlap nor touch. Everything else below the length is a
/// hole and reads as zeros, so a write at a large offset holds only the
/// bytes it wrote. A clone shares the bytes, which each copy copies, a
/// chunk at a time, only where it writes.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct Content {
    len: usize,
    // Extents by their first offset.
    extents: BTreeMap<usize, Bytes>,
}

impl Content {
    /// A file of `data`, stored as one extent.
    pub(super) fn from_vec(data: Vec<u8>) -> Self {
        let len = data.len();
        let mut extents = BTreeMap::new();
        if len > 0 {
            extents.insert(0, Bytes::from_vec(data));
        }
        Self { len, extents }
    }

    /// The length of the file.
    pub(super) fn len(&self) -> usize {
        self.len
    }

    /// The bytes held for the file: its length less its holes.
    pub(super) fn stored(&self) -> usize {
        self.extents.values().map(Bytes::len).sum()
    }

    /// How many blocks of `block` bytes hold data: those an extent reaches
    /// into, each once, as a file system allocates whole blocks. A hole
    /// takes none.
    pub(super) fn blocks(&self, block: usize) -> usize {
        let mut count = 0;
        // The last block counted: two extents may share one.
        let mut last: Option<usize> = None;
        for (s, data) in &self.extents {
            let first = s / block;
            let end = (s + data.len() - 1) / block;
            let from = match last {
                Some(l) if l >= first => l + 1,
                _ => first,
            };
            count += (end + 1).saturating_sub(from);
            last = Some(end);
        }
        count
    }

    /// How many of the bytes `start..end` are holes, or past the end.
    pub(super) fn unstored_in(&self, start: usize, end: usize) -> usize {
        let held: usize = self
            .overlapping(start, end)
            .map(|(s, data)| (s + data.len()).min(end) - s.max(start))
            .sum();
        (end - start) - held
    }

    /// Copy the bytes from `offset` into `buf`, holes as zeros, and return
    /// how many there were: up to the end of the file.
    pub(super) fn read(&self, offset: usize, buf: &mut [u8]) -> usize {
        let n = self.len.saturating_sub(offset).min(buf.len());
        let end = offset + n;
        buf[..n].fill(0);
        for (s, data) in self.overlapping(offset, end) {
            let from = s.max(offset);
            let to = (s + data.len()).min(end);
            data.copy_to(from - s, &mut buf[from - offset..to - offset]);
        }
        n
    }

    /// Write `data` at `offset`. The file grows to the end of the write,
    /// even an empty one, with a hole between its old end and `offset`.
    pub(super) fn write(&mut self, offset: usize, data: &[u8]) {
        let end = offset + data.len();
        self.len = self.len.max(end);
        if data.is_empty() {
            return;
        }
        // Inside one extent: overwrite in place.
        if let Some((&s, extent)) = self.extents.range_mut(..=offset).next_back()
            && s + extent.len() >= end
        {
            extent.write_at(offset - s, data);
            return;
        }
        // The extents the write overlaps or touches become one.
        let touched: Vec<usize> = self
            .extents
            .range(..=end)
            .rev()
            .take_while(|(s, extent)| *s + extent.len() >= offset)
            .map(|(s, _)| *s)
            .collect();
        let mut start = offset;
        let mut merged = Bytes::default();
        // The first of them is extended in place when it starts first.
        if let Some(&first) = touched.last()
            && first <= offset
        {
            start = first;
            merged = self.extents.remove(&first).expect("a touched extent");
        }
        let merged_end = touched
            .iter()
            .filter_map(|s| self.extents.get(s).map(|e| s + e.len()))
            .chain([end, start + merged.len()])
            .max()
            .expect("the write's own end");
        merged.grow(merged_end - start);
        for s in touched {
            if let Some(extent) = self.extents.remove(&s) {
                merged.write_bytes_at(s - start, &extent);
            }
        }
        merged.write_at(offset - start, data);
        self.extents.insert(start, merged);
    }

    /// Cut the file to `len`, or extend it with a hole.
    pub(super) fn set_len(&mut self, len: usize) {
        if len < self.len {
            self.extents.retain(|s, _| *s < len);
            if let Some((&s, extent)) = self.extents.iter_mut().next_back()
                && s + extent.len() > len
            {
                extent.truncate(len - s);
            }
        }
        self.len = len;
    }

    /// The whole content, holes as zeros.
    pub(super) fn to_vec(&self) -> Vec<u8> {
        let mut data = vec![0; self.len];
        for (s, extent) in &self.extents {
            extent.copy_to(0, &mut data[*s..s + extent.len()]);
        }
        data
    }

    /// The extents that overlap `start..end`, in order.
    fn overlapping(&self, start: usize, end: usize) -> impl Iterator<Item = (usize, &Bytes)> {
        // The extent that starts before `start` may reach into the range.
        let before = self
            .extents
            .range(..start)
            .next_back()
            .filter(|(s, e)| *s + e.len() > start);
        before
            .into_iter()
            .chain(self.extents.range(start..end))
            .map(|(s, e)| (*s, e))
    }
}

#[cfg(test)]
mod tests;
