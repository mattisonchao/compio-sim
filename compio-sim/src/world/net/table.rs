//! The network's tables: machine addresses, host names, bound ports and
//! `SO_REUSEPORT` groups.

use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::time::Duration;

use compio::driver::sim::SimHandle;

use super::{Addr, HOST_V4, HOST_V6, Kind, Net, TimeWait};
use crate::world::{Host, errno};

impl Net {
    /// Gives `host` its addresses: packets to them reach its sockets, and its
    /// sockets send from them.
    pub(crate) fn add_machine(&mut self, host: Host, v4: Ipv4Addr, v6: Ipv6Addr) {
        self.addrs.insert(host, (v4, v6));
        self.machines.insert(IpAddr::V4(v4), host);
        self.machines.insert(IpAddr::V6(v6), host);
    }

    /// Every machine host.
    pub(crate) fn machine_hosts(&self) -> impl Iterator<Item = Host> + '_ {
        self.addrs.keys().copied()
    }

    /// The address `host` sends from to other machines.
    pub(super) fn host_ip(&self, host: Host, v4: bool) -> IpAddr {
        match (self.addrs.get(&host), v4) {
            (Some((ip, _)), true) => IpAddr::V4(*ip),
            (Some((_, ip)), false) => IpAddr::V6(*ip),
            (None, true) => IpAddr::V4(HOST_V4),
            (None, false) => IpAddr::V6(HOST_V6),
        }
    }

    /// The host that receives what `from` sends to `addr`: `from` itself for
    /// loopback and Unix addresses, the machine with that address, or the
    /// root host for any other address.
    pub(super) fn route(&self, from: Host, addr: &Addr) -> Host {
        match addr {
            Addr::Inet(a) if !a.ip().is_loopback() && !a.ip().is_unspecified() => {
                self.machines.get(&a.ip()).copied().unwrap_or(Host::ROOT)
            }
            _ => from,
        }
    }

    /// A hash of the payload of every UDP datagram sent so far, in order,
    /// lost ones included.
    pub(crate) fn datagram_digest(&self) -> u64 {
        self.datagram_digest
    }

    pub(super) fn digest_datagram(&mut self, data: &[u8]) {
        // FNV-1a over the bytes, then the length, so that a split payload
        // hashes differently.
        let mut h = self.datagram_digest ^ 0xcbf2_9ce4_8422_2325;
        for &b in data {
            h = (h ^ u64::from(b)).wrapping_mul(0x0000_0100_0000_01b3);
        }
        h = (h ^ data.len() as u64).wrapping_mul(0x0000_0100_0000_01b3);
        self.datagram_digest = h;
    }

    pub(crate) fn add_host(&mut self, name: &str, ip: IpAddr) {
        self.hosts
            .entry(name.to_ascii_lowercase())
            .or_default()
            .push(ip);
    }

    pub(crate) fn remove_host(&mut self, name: &str) {
        self.hosts.remove(&name.to_ascii_lowercase());
    }

    pub(crate) fn resolve(&self, host: &str, port: u16) -> io::Result<Vec<SocketAddr>> {
        let host = host.to_ascii_lowercase();
        if host == "localhost" && !self.hosts.contains_key(&host) {
            return Ok(vec![SocketAddr::from((Ipv4Addr::LOCALHOST, port))]);
        }
        match self.hosts.get(&host) {
            Some(ips) => Ok(ips.iter().map(|ip| SocketAddr::new(*ip, port)).collect()),
            None => Err(io::Error::other(format!(
                "failed to lookup address information: {host}: Name or service not known"
            ))),
        }
    }

    pub(super) fn ephemeral_port(
        &mut self,
        kind: Kind,
        host: Host,
        ip: IpAddr,
        dual: bool,
    ) -> io::Result<u16> {
        let ports = self.ephemeral_ports(host);
        let span = ports.end() - ports.start() + 1;
        for _ in 0..span {
            let next = self.next_port.entry(host).or_default();
            let port = ports.start() + *next % span;
            *next = next.wrapping_add(1);
            let addr = SocketAddr::new(ip, port);
            if !self.in_use(kind, host, &Addr::Inet(addr), dual)
                && !(kind == Kind::Stream && self.in_time_wait(host, addr, dual))
            {
                return Ok(port);
            }
        }
        Err(errno(libc::EADDRINUSE))
    }

    /// Whether `addr` clashes with a bound address: the same, or a wildcard
    /// and a specific address on the same port. A dual-stack `[::]` (`dual`,
    /// for `addr`) clashes with every IPv4 address on its port too.
    pub(super) fn in_use(&self, kind: Kind, host: Host, addr: &Addr, dual: bool) -> bool {
        match addr {
            // Only an address on the same port can clash.
            Addr::Inet(a) if !self.bound.port_used(kind, host, a.port()) => false,
            Addr::Inet(a) => self.bound.iter().any(|((k, o, b), h)| {
                let Addr::Inet(b) = b else { return false };
                *k == kind && *o == host && overlaps(*a, dual, *b, self.dual_stack.contains(h))
            }),
            Addr::Unix(_) | Addr::Abstract(_) => {
                self.bound.contains_key(&(kind, host, addr.clone()))
            }
        }
    }

    /// Whether a TCP connection of `host` in TIME_WAIT holds an address that
    /// clashes with `addr`.
    fn in_time_wait(&self, host: Host, addr: SocketAddr, dual: bool) -> bool {
        self.time_wait_any(host, addr.port(), |t| {
            t.host == host && overlaps(addr, dual, t.addr, t.dual)
        })
    }

    /// Whether an entry in TIME_WAIT satisfies `f`, which holds only for an
    /// entry of `host` on `port`: every question asked of them is whether
    /// an address clashes, which needs the same port. The walk runs only
    /// when an entry holds the port.
    pub(super) fn time_wait_any(
        &self,
        host: Host,
        port: u16,
        f: impl FnMut(&TimeWait) -> bool,
    ) -> bool {
        self.time_wait_ports.contains_key(&(host, port)) && self.time_wait.iter().any(f)
    }

    /// Keeps the TIME_WAIT entries for which `keep` holds, and the count of
    /// each port with them.
    pub(super) fn retain_time_wait(&mut self, mut keep: impl FnMut(&TimeWait) -> bool) {
        let ports = &mut self.time_wait_ports;
        self.time_wait.retain(|t| {
            let kept = keep(t);
            if !kept && let Some(count) = ports.get_mut(&(t.host, t.addr.port())) {
                *count -= 1;
                if *count == 0 {
                    ports.remove(&(t.host, t.addr.port()));
                }
            }
            kept
        });
    }

    /// Drops the TIME_WAIT entries that ended by `now`.
    pub(super) fn expire_time_wait(&mut self, now: Duration) {
        if now < self.time_wait_earliest {
            return;
        }
        self.retain_time_wait(|t| t.until > now);
        self.time_wait_earliest = self
            .time_wait
            .iter()
            .map(|t| t.until)
            .min()
            .unwrap_or(Duration::MAX);
    }

    /// Holds an address in TIME_WAIT (or FIN_WAIT) until `entry.until`.
    pub(super) fn push_time_wait(&mut self, entry: TimeWait) {
        self.time_wait_earliest = self.time_wait_earliest.min(entry.until);
        let port = (entry.host, entry.addr.port());
        *self.time_wait_ports.entry(port).or_default() += 1;
        self.time_wait.push(entry);
    }

    /// The host of `conn`, a socket closed first whose connection still
    /// holds its address, so that the peer's packets to it cross the same
    /// links as before.
    pub(super) fn closing_host(&self, conn: SimHandle) -> Option<Host> {
        self.time_wait
            .iter()
            .find(|t| t.conn == conn)
            .map(|t| t.host)
    }

    /// Socket `conn` on `host` closed; the last packet it sent arrives at
    /// `at`.
    pub(super) fn note_closed(&mut self, now: Duration, conn: SimHandle, host: Host, at: Duration) {
        self.closed_in_flight.retain(|c| c.2 > now);
        if at > now {
            self.closed_in_flight.push((conn, host, at));
        }
    }

    /// Where a packet from `conn`, closed, leaves from, if known, and the
    /// time it must not arrive before: as a stream's packets, it travels
    /// behind what the socket sent.
    pub(super) fn closed_route(&self, conn: SimHandle, now: Duration) -> (Option<Host>, Duration) {
        match self
            .closed_in_flight
            .iter()
            .find(|c| c.0 == conn && c.2 > now)
        {
            Some(c) => (Some(c.1), c.2),
            None => (self.closing_host(conn), Duration::ZERO),
        }
    }

    /// `host` lost power: its connections in TIME_WAIT are gone.
    pub(crate) fn forget_time_wait(&mut self, host: Host) {
        self.retain_time_wait(|t| t.host != host);
    }

    /// The socket of `kind` bound to receive at `addr`.
    pub(super) fn lookup(&self, kind: Kind, host: Host, addr: &Addr) -> Option<SimHandle> {
        if let Some(h) = self.bound.get(&(kind, host, addr.clone())) {
            return Some(*h);
        }
        let Addr::Inet(a) = addr else { return None };
        let any = if a.is_ipv4() {
            IpAddr::V4(Ipv4Addr::UNSPECIFIED)
        } else {
            IpAddr::V6(Ipv6Addr::UNSPECIFIED)
        };
        let v6_any = Addr::Inet(SocketAddr::new(IpAddr::V6(Ipv6Addr::UNSPECIFIED), a.port()));
        self.bound
            .get(&(kind, host, Addr::Inet(SocketAddr::new(any, a.port()))))
            .copied()
            // A dual-stack `[::]` takes IPv4 traffic its port has no IPv4
            // socket for.
            .or_else(|| {
                self.bound
                    .get(&(kind, host, v6_any))
                    .copied()
                    .filter(|h| a.is_ipv4() && self.dual_stack.contains(h))
            })
    }

    pub(super) fn unbind(&mut self, kind: Kind, host: Host, addr: &Addr, h: SimHandle) {
        if matches!(addr, Addr::Unix(Some(_))) {
            self.unix_nodes.retain(|_, s| *s != h);
        }
        self.dual_stack.remove(&h);
        self.picked_port.remove(&h);
        let key = (kind, host, addr.clone());
        let listener = (host, addr.clone());
        if let Some(primary) = self.primary_of(&key, h) {
            let mut group = self.group(primary);
            self.reuse.remove(&primary);
            let program = self.programs.remove(&primary);
            // As in Linux, the group's last socket takes the leaving one's
            // place, so the program's indexes of the others stay.
            let at = group.iter().position(|m| *m == h).expect("in its group");
            group.swap_remove(at);
            match group.first().copied() {
                Some(next) => {
                    self.bound.insert(key, next);
                    if group.len() > 1 {
                        self.reuse.insert(next, group[1..].to_vec());
                    }
                    if let Some(program) = program {
                        self.programs.insert(next, program);
                    }
                    if self.listeners.get(&listener) == Some(&h) {
                        self.listeners.insert(listener.clone(), next);
                    }
                }
                None => {
                    self.bound.remove(&key);
                }
            }
        }
        if self.listeners.get(&listener) == Some(&h) {
            self.listeners.remove(&listener);
        }
        // Another connection that a connect gave the same port holds it
        // now.
        let key = (kind, host, addr.clone());
        if self.connect_unbind(h)
            && !self.bound.contains_key(&key)
            && let Addr::Inet(a) = addr
            && self.connect_addr_used(host, *a)
            && let Some(next) = self
                .connect_bound
                .iter()
                .find(|(_, (o, b))| *o == host && b == a)
                .map(|(other, _)| *other)
        {
            self.bound.insert(key, next);
        }
    }

    /// The bound socket of the group `h` belongs to at `key`: `h` itself, or
    /// the socket whose address it shares.
    pub(super) fn primary_of(&self, key: &(Kind, Host, Addr), h: SimHandle) -> Option<SimHandle> {
        let primary = *self.bound.get(key)?;
        (primary == h || self.reuse.get(&primary).is_some_and(|m| m.contains(&h)))
            .then_some(primary)
    }

    /// The socket a datagram or connection for the group of `primary` goes
    /// to, by its program run on `packet`: `None` without a program or when
    /// it returns an index past the end of `candidates`.
    pub(super) fn steer(
        &self,
        primary: SimHandle,
        candidates: &[SimHandle],
        packet: &[u8],
    ) -> Option<SimHandle> {
        let index = self.programs.get(&primary)?.run(packet);
        candidates.get(usize::try_from(index).ok()?).copied()
    }

    /// Whether `h` shares the address of another socket.
    pub(super) fn is_member(&self, h: SimHandle) -> bool {
        self.reuse.values().any(|members| members.contains(&h))
    }

    /// The sockets other than `primary` that share its address.
    pub(super) fn members(&self, primary: SimHandle) -> &[SimHandle] {
        self.reuse.get(&primary).map_or(&[], Vec::as_slice)
    }

    /// `primary` and the sockets that share its address.
    pub(super) fn group(&self, primary: SimHandle) -> Vec<SimHandle> {
        let mut group = vec![primary];
        group.extend(self.reuse.get(&primary).into_iter().flatten().copied());
        group
    }
}

/// Whether addresses `a` and `b` clash on one host: the same port, and the
/// same address or a wildcard and a specific address of its family. A
/// dual-stack `[::]` (`a_dual`, `b_dual`) clashes with every IPv4 address on
/// its port too.
pub(super) fn overlaps(a: SocketAddr, a_dual: bool, b: SocketAddr, b_dual: bool) -> bool {
    let clash = if b.is_ipv4() == a.is_ipv4() {
        b.ip() == a.ip() || b.ip().is_unspecified() || a.ip().is_unspecified()
    } else if a.is_ipv4() {
        b_dual
    } else {
        a_dual
    };
    b.port() == a.port() && clash
}

impl Net {
    /// A connect gave stream `h` of `host` the address `local`.
    pub(super) fn connect_bind(&mut self, h: SimHandle, host: Host, local: SocketAddr) {
        if let Some(old) = self.connect_bound.insert(h, (host, local)) {
            self.connect_addr_gone(old);
        }
        *self.connect_addrs.entry((host, local)).or_default() += 1;
    }

    /// `h` no longer holds the address a connect gave it. Returns whether
    /// it held one.
    fn connect_unbind(&mut self, h: SimHandle) -> bool {
        let Some(old) = self.connect_bound.remove(&h) else {
            return false;
        };
        self.connect_addr_gone(old);
        true
    }

    fn connect_addr_gone(&mut self, key: (Host, SocketAddr)) {
        if let Some(count) = self.connect_addrs.get_mut(&key) {
            *count -= 1;
            if *count == 0 {
                self.connect_addrs.remove(&key);
            }
        }
    }

    /// Whether a connect gave a stream of `host` the address `local`.
    pub(super) fn connect_addr_used(&self, host: Host, local: SocketAddr) -> bool {
        self.connect_addrs.contains_key(&(host, local))
    }
}
