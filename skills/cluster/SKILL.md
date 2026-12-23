---
name: cluster
description: Simulate a cluster with compio-sim — processes that crash and restart, machines with their own addresses and disks, datacenters, thread-per-core processes, lifecycle callbacks and the scheduling strategies. Use when testing a distributed system, crash recovery or a multi-core server under simulation.
---

# Processes, machines and cores

A simulation runs a cluster on one thread: datacenters hold machines, machines run processes, and a process has one or more cores. Everything below works in a plain build; with `RUSTFLAGS="--cfg compio_sim"` on Linux each machine also gets its own network stack and disk.

## Quick tests: hosts and clients

```rust
use std::time::Duration;

let mut sim = compio_sim::Sim::new();
sim.host("server", || async {
    // The server's main. It runs again after every restart.
    serve("0.0.0.0:80").await;
});
sim.client("client", async {
    let reply = call("server:80").await;
    assert_eq!(reply, "pong");
});
sim.run().unwrap(); // returns when every client has finished
```

`host` adds a machine with one process; `client` adds one that runs its future once. With `--cfg compio_sim`, `"server"` resolves to the server machine's address.

## Processes

```rust
use compio_sim::process;

let server = process::spawn("server", || async { serve().await });
process::kill(server);     // a crash: every task of the process is dropped
process::restart(server);  // a new incarnation runs `main` again
assert!(process::is_alive(server));
```

- `main` is a factory (`Fn() -> impl Future`), called at every boot.
- Every task a process spawns, at any depth, belongs to it. A kill drops them wherever they wait, on every core, before any other task runs. Waiters get `JoinError::Cancelled`.
- A kill closes what the process opened, as its OS would: peers get a FIN (or a RST with unread data), file locks are released. Its disk stays.
- `process::current()` tells code which process it runs in; `None` in the test body.
- A panic in a process fails the whole run.
- State in `static`s and `thread_local!`s is shared by all processes and survives kills. Use `process_local!` (see the buggify skill) for state a crash must lose, and `core_local!` for a `thread_local!` each core should have on its own.

## Machines and datacenters

```rust
use compio_sim::{machine, process};

let dc = machine::add_datacenter();
let db = machine::add("db-1", dc);              // 10.0.1.1
process::spawn_on(db, "server", || async { /* ... */ });
process::spawn_on(db, "backup", || async { /* ... */ });

machine::kill(db);    // power loss: all its processes die
machine::reboot(db);  // boots it and all its processes
machine::wipe(db);    // replaces its disk with an empty one; it stays down
machine::kill_datacenter(dc);
```

`process::spawn` gives a process a machine of its own, named like the process.

Fault rules and helpers can target a node by name instead of keeping their own map: `machine::by_name("db-1")` and `process::by_name("server")` return the first handle with that name (or `None`), and `Machine::name()` and `Process::name()` read it back. An empty name becomes `machine-<number>` or `process-<number>`. Names survive kills and reboots. The trace keeps them too: `trace.process_name(p)`, `trace.describe(event)` and the trace's `Display` show events such as `stop core 1 of process 0 ("server" on "db-1")`, and a run that does not replay names the processes its first differing events are about.

With `--cfg compio_sim`, a machine has:

- one IPv4 address, `10.<datacenter>.<n>.1`, and its name in DNS;
- its own ports, loopback and Unix socket paths, shared by its processes;
- its own disk (`compio_sim::fs::Disk::from_machine(machine)`), which outlives its processes.

A machine kill is a power loss: its sockets vanish without a FIN, and its disk loses what was not synced. While the machine is down it still answers what reaches it, as a machine with no sockets would: a connect to it is refused, data sent to it resets the connection, and a datagram to it draws a refusal; a peer that sends no data (a FIN included) stays half-open, until its own timeouts. To test a silent outage, where clients get no answer at all, cut the machine off with `net::partition` and heal only after it boots again. The code of the test body is a host of its own, with its own disk.

A disk is strict by default: a rename is durable only once both directories are synced, and it may survive a power loss while the renamed file's unsynced writes do not, which is all POSIX promises. So writing a temporary file and renaming it over the old one without an fsync can leave an empty or torn file. ext4 in its default `data=ordered` mode, with its default `auto_da_alloc` option, detects this replace-via-rename pattern and writes the file's data before it commits the rename ([kernel docs](https://docs.kernel.org/admin-guide/ext4.html)). `disk.set_rename_ordering(RenameOrdering::Lenient)` models that: after a power loss, a rename over an existing file leaves the old file or the whole new content. A rename to a new name, and writes made after the rename, are not ordered, as on ext4. Keep strict to test code that must run on any file system.

Each packet takes 50 µs to 2 ms one way; `Builder::net_latency` sets the range, zero included. Streams behave like TCP under load. On 0.4.x datagrams have no buffer limit: a UDP receiver that falls behind never drops for overflow, and a Unix datagram sender never blocks or gets `EAGAIN`, however much its receiver leaves unread (#287); exercise loss with `net::set_udp_loss`, and back-pressure with a bounded queue of the program's own. On 0.4.x a datagram to a multicast group or a broadcast address is accepted and reaches no one, though joining a group succeeds (#94 delivers them in 0.5.0); test group traffic by sending to each member's own address. On 0.4.x a listener's backlog is not modelled: TCP and Unix listeners queue any number of connections, so a burst of connects never waits or is refused (#292); test overload with a limit in the server itself. A read returns between one byte and what has arrived, drawn from the seed, so code must handle short reads; `Builder::max_read_chunk` caps the size to make them shorter. A write waits while its socket's send buffer and the peer's receive buffer (`SO_SNDBUF`, `SO_RCVBUF`) hold bytes the peer has not read. A TCP connect across a partition waits until it heals; with `Builder::connect_timeout` it fails with `TimedOut` instead. TCP keep-alive works as on Linux, with its defaults: once a connection with `SO_KEEPALIVE` has heard nothing from its peer for `TCP_KEEPIDLE`, it probes every `TCP_KEEPINTVL`, and after `TCP_KEEPCNT` unanswered probes (the peer is behind a partition or its machine is off) reads fail with `TimedOut`; a rebooted peer resets it at the first probe. Options set through `socket2` on compio's fd reach the simulated socket, as compio-net's own setters do. `getsockopt(IPPROTO_TCP, TCP_INFO)` answers with a Linux `struct tcp_info` filled from the connection: its state, the bytes sent, acknowledged and received, the segments in and out, a smoothed round-trip time and its variation (twice the simulated one-way delay of each packet, smoothed as RFC 6298 does), and the delivery rate. The simulated network never retransmits and has no congestion control, so the retransmit count is zero and the congestion window stays at ten segments; fields with no model are zero. A listener reports `LISTEN`, and UDP and Unix sockets fail with `EOPNOTSUPP`, as on Linux. Sockets built with `socket2` or `std::net` (create, set options, bind, listen, or a blocking connect) are simulated sockets of the calling process, ready to hand to compio with `from_std`. Duplicates of their fds (`try_clone`, `dup`, `dup2`, `dup3`, `fcntl(F_DUPFD)`) are fds of the same socket, which stays open, holding its address, until the last of them is closed. On 0.4.x fds sent over a Unix socket with `SCM_RIGHTS` are dropped without an error: the data arrives with no control message. To hand a port to a new process, use `SO_REUSEPORT` instead: the new process binds the port before the old one closes its listener. Each machine also has an IPv6 address, `Machine::ip6()`, and an IPv6 socket bound to `[::]` takes IPv4 too, naming it `::ffff:a.b.c.d`; with `IPV6_V6ONLY` set, binding an IPv4-mapped address fails with `EINVAL`, as on Linux. `net::rebind_nat(group, Rebinding::Port)` (or `Address`) moves the UDP flows of a group's clients to a new source port (or address), as a NAT rebinding does to a QUIC client; the `NatRebinding` fault workload does it at random times.

Binding follows Linux. A TCP port stays held while connections on it are open, accepted ones included, and after the side that closes first closes: in FIN_WAIT until the peer's FIN arrives (at most 60 virtual seconds), then for 60 virtual seconds of TIME_WAIT. A reset, or data reaching the closed side before the peer's FIN, frees the port at once, and a power loss forgets it. Closing with `SO_LINGER` on and a zero timeout aborts instead: the peer gets a RST (`ConnectionReset`) and the port is free at once. A bind over a held port fails with `AddrInUse` unless both the new socket and the one that held the port set `SO_REUSEADDR` (accepted connections take it from their listener; `TcpListener::bind` sets it) or both set `SO_REUSEPORT`; without `SO_REUSEPORT` on both, nothing binds over an active listener. So a restarted server rebinds at once only if it and its previous run set `SO_REUSEADDR`. `Builder::time_wait` changes the duration, and `None` turns TIME_WAIT off.

An accept that is cancelled (its future dropped, or its task cancelled) gives up its claim on the listen queue: a connection that arrives later waits for the next accept. On io_uring an accept can still complete in the kernel just as it is cancelled, and the driver then closes the connection it took, so its client sees it close although no accept returned it. `Builder::cancelled_accept_lands(p)` models that race: a cancel that finds a connection queued takes and closes the head of the queue with probability `p`. `net::set_cancelled_accept_lands` changes it at run time, until `net::heal_all`. It is off by default.

## Cores

A thread-per-core program starts one runtime per core. In a simulation, give the process cores and start the per-core work with `spawn_on_core` instead of threads:

```rust
use compio_sim::process;

process::Builder::new("server").cores(4).spawn(|| async {
    for core in 0..4 {
        process::spawn_on_core(core, async move {
            let socket = compio::net::TcpSocket::new_v4().await.unwrap();
            socket.set_reuseport(true).unwrap();
            socket.bind("0.0.0.0:80".parse().unwrap()).await.unwrap();
            let listener = socket.listen(128).await.unwrap();
            serve_on(listener, compio_sim::core_index().unwrap()).await;
        })
        .detach();
    }
});
```

- Each core is a compio runtime; `main` runs on core 0. Wakers and channels work across cores.
- With `SO_REUSEPORT`, new connections spread over the cores' listeners at random, and UDP datagrams of one sender stay on one socket.
- A classic BPF program attached with `SO_ATTACH_REUSEPORT_CBPF` (through libc `setsockopt`, as on Linux) picks the socket instead, for groups made with compio or with `socket2`: it returns the index in the group, in bind order, and the last socket takes the place of one that leaves. It runs on a datagram's payload, or on a SYN's payload, which is empty. An index past the end falls back to the hash. `SO_DETACH_REUSEPORT_BPF` removes it.
- An accepted socket can move to another core: take it out with `SharedFd::take`, then adopt it there with `TcpStream::from_std`.
- A kill ends all cores together; a restart reuses them.
- All cores run on one OS thread, so they share every `thread_local!`. Declare per-thread registries with `core_local!` (see the buggify skill) to give each core its own.

### Stopping one core

`Process::stop_core` ends one core while the others keep running, as when one thread of a thread-per-core server dies:

```rust
let server = process::Builder::new("server").cores(4).spawn(main);
// ... connections spread over the cores ...
server.stop_core(2);
assert!(server.is_core_stopped(2));
```

- The core's tasks are dropped before any other task runs, as in a kill; whoever awaits one gets `JoinError::Cancelled`.
- With `--cfg compio_sim`, the sockets the core holds close, so their peers see EOF or a reset. A socket belongs to the core that opened or accepted it, or to the last core that used it after a hand-over. Its listeners leave their `SO_REUSEPORT` groups, so new connections go to the other cores.
- `spawn_on_core` onto a stopped core panics; `try_spawn_on_core` returns `SpawnError::Stopped`.
- With `--cfg compio_sim`, the core's `core_local!` values are dropped, as a dead thread's thread-locals are; the core makes fresh ones when work runs there again.
- `Process::start_core` brings the core back empty. A restart boots every core.
- The stop and the start are in the trace (`Event::CoreStop`, `Event::CoreStart`), so a seed replays them at the same step.

## Lifecycle callbacks

Code that keeps its own fakes next to the simulation registers a callback to lose state the same way:

```rust
use compio_sim::lifecycle::{self, LifecycleEvent};

lifecycle::on_event(move |event| match event {
    LifecycleEvent::PowerLoss(machine) => fake_store.lose_unsynced(*machine),
    LifecycleEvent::DiskWipe(machine) => fake_store.erase(*machine),
    _ => {}
});
```

Events: `ProcessKill`, `ProcessBoot`, `PowerLoss`, `MachineBoot`, `DiskWipe`, in causal order (a power loss comes before the kills of its processes). Callbacks run in registration order, outside any process. During a process kill or boot, `process_local!` values read in the callback are that incarnation's.

## Interleavings

`Builder::scheduling` picks the order of runnable tasks, inside each core and between cores and processes:

| Strategy | Use it for |
|---|---|
| `Scheduling::Random` (default) | A uniform random choice at every step; each seed explores its own interleaving |
| `Scheduling::Pct { depth, steps }` | Probabilistic concurrency testing: finds a bug that needs `depth` ordering constraints with known probability; set `steps` near the number of polls a run takes |
| `Scheduling::Fifo` | compio's own order, the same for every seed; for debugging |

Every choice comes from the seed and replays. Randomness is split into streams (`Stream::User` for `compio_sim::rand`, `Sched`, `Net`, `Disk`), so drawing one more number in a test does not change the network latencies or the task order.
