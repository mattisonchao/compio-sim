//! The bound sockets of the network, by kind, host and address, with how
//! many inet addresses hold each port.

use std::collections::BTreeMap;
use std::collections::btree_map::{Iter, Range};
use std::ops::RangeBounds;

use compio::driver::sim::SimHandle;

use super::{Addr, Kind};
use crate::world::Host;

type Key = (Kind, Host, Addr);

/// A map from (kind, host, address) to the socket bound there. It also
/// counts the inet addresses bound on each port of a host, so a question
/// that only a socket on that port can answer, as whether an address
/// clashes with one bound, skips the walk when the port is free.
#[derive(Default)]
pub(super) struct Bound {
    sockets: BTreeMap<Key, SimHandle>,
    // (kind, host, port) -> inet keys in `sockets` on that port.
    ports: BTreeMap<(Kind, Host, u16), usize>,
}

impl Bound {
    pub(super) fn get(&self, key: &Key) -> Option<&SimHandle> {
        self.sockets.get(key)
    }

    pub(super) fn contains_key(&self, key: &Key) -> bool {
        self.sockets.contains_key(key)
    }

    pub(super) fn insert(&mut self, key: Key, h: SimHandle) -> Option<SimHandle> {
        let port = port_of(&key);
        let old = self.sockets.insert(key, h);
        if old.is_none()
            && let Some(port) = port
        {
            *self.ports.entry(port).or_default() += 1;
        }
        old
    }

    /// Binds `h` at `key` unless a socket is bound there already.
    pub(super) fn insert_if_absent(&mut self, key: Key, h: SimHandle) {
        if !self.sockets.contains_key(&key) {
            self.insert(key, h);
        }
    }

    pub(super) fn remove(&mut self, key: &Key) -> Option<SimHandle> {
        let old = self.sockets.remove(key);
        if old.is_some()
            && let Some(port) = port_of(key)
            && let Some(count) = self.ports.get_mut(&port)
        {
            *count -= 1;
            if *count == 0 {
                self.ports.remove(&port);
            }
        }
        old
    }

    pub(super) fn iter(&self) -> Iter<'_, Key, SimHandle> {
        self.sockets.iter()
    }

    pub(super) fn range<R: RangeBounds<Key>>(&self, range: R) -> Range<'_, Key, SimHandle> {
        self.sockets.range(range)
    }

    /// Whether any inet address of `kind` on `host` is bound with `port`.
    /// Two inet addresses clash only on the same port, so when this is
    /// false none bound clashes with an address on `port`.
    pub(super) fn port_used(&self, kind: Kind, host: Host, port: u16) -> bool {
        self.ports.contains_key(&(kind, host, port))
    }
}

fn port_of((kind, host, addr): &Key) -> Option<(Kind, Host, u16)> {
    match addr {
        Addr::Inet(a) => Some((*kind, *host, a.port())),
        Addr::Unix(_) | Addr::Abstract(_) => None,
    }
}
