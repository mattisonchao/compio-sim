//! The connections that hold their address after closing first, indexed
//! by socket, by address and by when they end.

use std::cmp::Reverse;
use std::collections::BinaryHeap;
use std::time::Duration;

use compio::driver::sim::SimHandle;

use super::TimeWait;
use super::port_index::{IdMap, PortIndex};
use crate::world::Host;

/// The TIME_WAIT (and FIN_WAIT) entries, at most one per closed socket.
///
/// Every question asked of them names the socket, the (host, port) or the
/// time, and each has its index, so none walks every entry. The maps are
/// looked up, never walked to decide anything, and hash with no random
/// keys.
#[derive(Default)]
pub(super) struct TimeWaits {
    by_conn: IdMap<SimHandle, TimeWait>,
    by_port: PortIndex,
    // When each entry ends, earliest first: no later than each entry's end.
    // A FIN that moves an end later leaves its item, which re-queues the
    // entry when it comes up; one that moves it earlier pushes a new item.
    // A removed entry leaves its item behind, skipped when it comes up.
    by_until: BinaryHeap<Reverse<(Duration, SimHandle)>>,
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
        self.by_port.any(host, port, |c| f(&self.by_conn[&c]))
    }

    /// Holds `entry`'s address until `entry.until`.
    pub(super) fn push(&mut self, entry: TimeWait) {
        let conn = entry.conn;
        self.by_port.insert(entry.host, entry.addr.port(), conn);
        self.by_until.push(Reverse((entry.until, conn)));
        let old = self.by_conn.insert(conn, entry);
        debug_assert!(old.is_none(), "a closed socket enters TIME_WAIT once");
    }

    /// Lets the entry of `conn` go.
    pub(super) fn remove(&mut self, conn: SimHandle) -> Option<TimeWait> {
        let entry = self.by_conn.remove(&conn)?;
        self.by_port.remove(entry.host, entry.addr.port(), conn);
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
