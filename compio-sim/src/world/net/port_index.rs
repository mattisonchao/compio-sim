//! Sockets indexed by the (host, port) they hold.

use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet};
use std::hash::BuildHasherDefault;

use compio::driver::sim::SimHandle;

use crate::world::{Host, IdHasher};

/// A hash map with no random keys, for maps that are looked up and never
/// walked to decide anything.
pub(super) type IdMap<K, V> = HashMap<K, V, BuildHasherDefault<IdHasher>>;

/// The sockets on each (host, port). Mostly one; the connections a
/// listener accepted all share its port, so many is a set, which each
/// socket joins and leaves in O(1); a question asks whether any of them
/// matches, so the set's order decides nothing.
#[derive(Default)]
pub(super) struct PortIndex {
    map: IdMap<(Host, u16), Holders>,
}

enum Holders {
    One(SimHandle),
    Many(HashSet<SimHandle, BuildHasherDefault<IdHasher>>),
}

impl PortIndex {
    /// `h` holds `port` on `host`.
    pub(super) fn insert(&mut self, host: Host, port: u16, h: SimHandle) {
        match self.map.entry((host, port)) {
            Entry::Vacant(v) => {
                v.insert(Holders::One(h));
            }
            Entry::Occupied(mut o) => {
                let holders = o.get_mut();
                match holders {
                    Holders::One(first) if *first == h => {}
                    Holders::One(first) => {
                        *holders = Holders::Many([*first, h].into_iter().collect())
                    }
                    Holders::Many(set) => {
                        set.insert(h);
                    }
                }
            }
        }
    }

    /// `h` no longer holds `port` on `host`.
    pub(super) fn remove(&mut self, host: Host, port: u16, h: SimHandle) {
        if let Entry::Occupied(mut o) = self.map.entry((host, port)) {
            let empty = match o.get_mut() {
                Holders::One(first) => *first == h,
                Holders::Many(set) => {
                    set.remove(&h);
                    set.is_empty()
                }
            };
            if empty {
                o.remove();
            }
        }
    }

    /// Whether a socket on `port` of `host` satisfies `f`.
    pub(super) fn any(&self, host: Host, port: u16, mut f: impl FnMut(SimHandle) -> bool) -> bool {
        match self.map.get(&(host, port)) {
            None => false,
            Some(Holders::One(h)) => f(*h),
            Some(Holders::Many(set)) => set.iter().any(|h| f(*h)),
        }
    }
}
