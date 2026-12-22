//! A map keyed by handle, for the world's objects and their owners.

use std::collections::HashMap;
use std::hash::{BuildHasherDefault, Hasher};

use compio::driver::sim::SimHandle;

/// A map from handles to `V`. A lookup hashes the handle, which the world
/// does several times per op, while every walk over the map goes in handle
/// order, the order the world has always seen its objects in, and costs no
/// more than a walk over a vector.
pub(crate) struct HandleMap<V> {
    // The entries in handle order. A removed entry stays, empty, until
    // enough have gone that the vector is compacted.
    slots: Vec<(SimHandle, Option<V>)>,
    // The slot of each handle in `slots`, removed ones included.
    index: HashMap<SimHandle, usize, BuildHasherDefault<HandleHasher>>,
    // How many slots are empty.
    removed: usize,
}

impl<V> Default for HandleMap<V> {
    fn default() -> Self {
        Self {
            slots: Vec::new(),
            index: HashMap::default(),
            removed: 0,
        }
    }
}

impl<V> HandleMap<V> {
    pub(crate) fn find(&self, h: &SimHandle) -> Option<&V> {
        let &i = self.index.get(h)?;
        self.slots[i].1.as_ref()
    }

    pub(crate) fn find_mut(&mut self, h: &SimHandle) -> Option<&mut V> {
        let &i = self.index.get(h)?;
        self.slots[i].1.as_mut()
    }

    pub(crate) fn insert(&mut self, h: SimHandle, value: V) -> Option<V> {
        if let Some(&i) = self.index.get(&h) {
            let old = self.slots[i].1.replace(value);
            if old.is_none() {
                self.removed -= 1;
            }
            return old;
        }
        // The world gives out handles in increasing order, so a new one
        // almost always goes last.
        if self.slots.last().is_none_or(|(last, _)| *last < h) {
            self.index.insert(h, self.slots.len());
            self.slots.push((h, Some(value)));
        } else {
            let at = self.slots.partition_point(|(k, _)| *k < h);
            self.slots.insert(at, (h, Some(value)));
            self.reindex();
        }
        None
    }

    pub(crate) fn remove(&mut self, h: &SimHandle) -> Option<V> {
        let &i = self.index.get(h)?;
        let old = self.slots[i].1.take();
        if old.is_some() {
            self.removed += 1;
            // Compact once most slots are empty, so a walk costs at most
            // about twice the entries left.
            if self.removed > 16 && self.removed * 2 > self.slots.len() {
                self.slots.retain(|(_, v)| v.is_some());
                self.removed = 0;
                self.reindex();
            }
        }
        old
    }

    /// The entries in handle order.
    pub(crate) fn iter(&self) -> impl Iterator<Item = (&SimHandle, &V)> {
        self.slots
            .iter()
            .filter_map(|(h, v)| v.as_ref().map(|v| (h, v)))
    }

    /// The values in handle order.
    pub(crate) fn values(&self) -> impl Iterator<Item = &V> {
        self.slots.iter().filter_map(|(_, v)| v.as_ref())
    }

    /// The entries in handle order, mutably.
    pub(crate) fn iter_mut(&mut self) -> impl Iterator<Item = (&SimHandle, &mut V)> {
        self.slots
            .iter_mut()
            .filter_map(|(h, v)| v.as_mut().map(|v| (&*h, v)))
    }

    fn reindex(&mut self) {
        self.index.clear();
        for (i, (h, _)) in self.slots.iter().enumerate() {
            self.index.insert(*h, i);
        }
    }
}

/// Hashes a handle by multiplying its id by an odd constant: consecutive
/// handles, as the world gives them out, land in distinct buckets. It has no
/// random keys, so it never draws from the thread's hash-map keys.
#[derive(Default)]
pub(crate) struct HandleHasher(u64);

impl Hasher for HandleHasher {
    fn finish(&self) -> u64 {
        self.0
    }

    fn write_u64(&mut self, n: u64) {
        self.0 = (self.0 ^ n).wrapping_mul(0x9e37_79b9_7f4a_7c15);
    }

    fn write(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.write_u64(u64::from(b));
        }
    }
}

#[cfg(test)]
mod tests;
