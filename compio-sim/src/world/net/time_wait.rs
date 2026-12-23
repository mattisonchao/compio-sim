//! The connections that hold their address after closing first, indexed
//! by socket, by address and by when they end.

use std::cmp::Reverse;
use std::collections::hash_map::Entry;
use std::collections::{BinaryHeap, HashMap};
use std::hash::BuildHasherDefault;
use std::time::Duration;

use compio::driver::sim::SimHandle;

use super::TimeWait;
use crate::world::{Host, IdHasher};

type IdMap<K, V> = HashMap<K, V, BuildHasherDefault<IdHasher>>;

/// The TIME_WAIT (and FIN_WAIT) entries, at most one per closed socket.
///
/// Every question asked of them names the socket, the (host, port) or the
/// time, and each has its index, so none walks every entry. The maps are
/// looked up, never walked to decide anything, and hash with no random
/// keys.
#[derive(Default)]
pub(super) struct TimeWaits {
    by_conn: IdMap<SimHandle, TimeWait>,
    by_port: IdMap<(Host, u16), Holders>,
    // When each entry ends, earliest first: no later than each entry's end.
    // A FIN that moves an end later leaves its item, which re-queues the
    // entry when it comes up; one that moves it earlier pushes a new item.
    // A removed entry leaves its item behind, skipped when it comes up.
    by_until: BinaryHeap<Reverse<(Duration, SimHandle)>>,
}

/// The entries on one (host, port): mostly one.
enum Holders {
    One(SimHandle),
    Many(Vec<SimHandle>),
}

impl Holders {
    fn as_slice(&self) -> &[SimHandle] {
        match self {
            Self::One(conn) => std::slice::from_ref(conn),
            Self::Many(conns) => conns,
        }
    }
}

impl TimeWaits {
    /// The entry of the socket `conn`.
    pub(super) fn get(&self, conn: SimHandle) -> Option<&TimeWait> {
        self.by_conn.get(&conn)
    }

    /// Whether an entry of `host` on `port` satisfies `f`.
    pub(super) fn any_on(
        &self,
        host: Host,
        port: u16,
        mut f: impl FnMut(&TimeWait) -> bool,
    ) -> bool {
        self.by_port
            .get(&(host, port))
            .is_some_and(|holders| holders.as_slice().iter().any(|c| f(&self.by_conn[c])))
    }

    /// Holds `entry`'s address until `entry.until`.
    pub(super) fn push(&mut self, entry: TimeWait) {
        let conn = entry.conn;
        match self.by_port.entry((entry.host, entry.addr.port())) {
            Entry::Vacant(v) => {
                v.insert(Holders::One(conn));
            }
            Entry::Occupied(mut o) => {
                let holders = o.get_mut();
                match holders {
                    Holders::One(first) => *holders = Holders::Many(vec![*first, conn]),
                    Holders::Many(conns) => conns.push(conn),
                }
            }
        }
        self.by_until.push(Reverse((entry.until, conn)));
        let old = self.by_conn.insert(conn, entry);
        debug_assert!(old.is_none(), "a closed socket enters TIME_WAIT once");
    }

    /// Lets the entry of `conn` go.
    pub(super) fn remove(&mut self, conn: SimHandle) -> Option<TimeWait> {
        let entry = self.by_conn.remove(&conn)?;
        if let Entry::Occupied(mut o) = self.by_port.entry((entry.host, entry.addr.port())) {
            let empty = match o.get_mut() {
                Holders::One(_) => true,
                Holders::Many(conns) => {
                    conns.retain(|c| *c != conn);
                    conns.is_empty()
                }
            };
            if empty {
                o.remove();
            }
        }
        Some(entry)
    }

    /// The peer's FIN reached `conn` in FIN_WAIT, by `now`: its TIME_WAIT
    /// lasts until `until`.
    pub(super) fn fin_received(&mut self, conn: SimHandle, now: Duration, until: Duration) {
        if let Some(t) = self.by_conn.get_mut(&conn)
            && !t.fin_received
            && t.until > now
        {
            t.fin_received = true;
            if until < t.until {
                self.by_until.push(Reverse((until, conn)));
            }
            t.until = until;
        }
    }

    /// Drops the entries that ended by `now`.
    pub(super) fn expire(&mut self, now: Duration) {
        while let Some(&Reverse((until, conn))) = self.by_until.peek()
            && until <= now
        {
            self.by_until.pop();
            match self.by_conn.get(&conn) {
                Some(t) if t.until == until => {
                    self.remove(conn);
                }
                // Its end moved later: it waits for that.
                Some(t) if t.until > until => self.by_until.push(Reverse((t.until, conn))),
                _ => {}
            }
        }
    }

    /// Drops every entry of `host`, which lost power.
    pub(super) fn forget(&mut self, host: Host) {
        let conns: Vec<SimHandle> = self
            .by_conn
            .values()
            .filter(|t| t.host == host)
            .map(|t| t.conn)
            .collect();
        for conn in conns {
            self.remove(conn);
        }
    }
}
