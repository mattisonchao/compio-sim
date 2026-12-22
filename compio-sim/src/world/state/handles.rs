//! A map keyed by handle, for the world's objects and their owners.

use std::collections::{BTreeSet, HashMap};
use std::hash::{BuildHasherDefault, Hasher};

use compio::driver::sim::SimHandle;

/// A map from handles to `V`. A lookup hashes the handle, which the world
/// does several times per op, while every walk over the map goes in handle
/// order, the order the world has always seen its objects in.
pub(crate) struct HandleMap<V> {
    values: HashMap<SimHandle, V, BuildHasherDefault<HandleHasher>>,
    // The handles in `values`, in order.
    order: BTreeSet<SimHandle>,
}

impl<V> Default for HandleMap<V> {
    fn default() -> Self {
        Self {
            values: HashMap::default(),
            order: BTreeSet::new(),
        }
    }
}

impl<V> HandleMap<V> {
    pub(crate) fn find(&self, h: &SimHandle) -> Option<&V> {
        self.values.get(h)
    }

    pub(crate) fn find_mut(&mut self, h: &SimHandle) -> Option<&mut V> {
        self.values.get_mut(h)
    }

    pub(crate) fn insert(&mut self, h: SimHandle, value: V) -> Option<V> {
        self.order.insert(h);
        self.values.insert(h, value)
    }

    pub(crate) fn remove(&mut self, h: &SimHandle) -> Option<V> {
        self.order.remove(h);
        self.values.remove(h)
    }

    /// The entries in handle order.
    pub(crate) fn iter(&self) -> impl Iterator<Item = (&SimHandle, &V)> {
        self.order.iter().map(|h| {
            (
                h,
                self.values
                    .get(h)
                    .expect("every ordered handle has a value"),
            )
        })
    }

    /// The values in handle order.
    pub(crate) fn values(&self) -> impl Iterator<Item = &V> {
        self.iter().map(|(_, v)| v)
    }

    /// The entries in handle order, mutably.
    pub(crate) fn iter_mut(&mut self) -> impl Iterator<Item = (&SimHandle, &mut V)> {
        let mut entries: Vec<(&SimHandle, &mut V)> = self.values.iter_mut().collect();
        entries.sort_unstable_by_key(|(h, _)| **h);
        entries.into_iter()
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
