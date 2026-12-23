---
name: workloads
description: Test a distributed system the FoundationDB way with compio-sim - a cluster of processes on machines in datacenters, workloads that drive and check it, fault workloads (crashes, partitions, clogs, resets, random connection failures, datagram chaos, disk failures, clock skew), swarm-drawn configuration per seed, a linearizability checker and sometimes!/always! coverage. Use when writing a cluster-level simulated test or debugging one.
---

# Workloads, faults and checkers

A `TestSpec` describes a whole run: the cluster, the work it serves, and the faults it suffers. Every seed draws its own cluster shape, the fault workloads that are on, knob values and whether `buggify!` fires (swarm testing), so a sweep of seeds covers many configurations. Network and disk faults need `--cfg compio_sim` (Linux); crashes and clock skew work without it.

The example in this folder is a tiny replicated register ([`src/register.rs`](src/register.rs)): three to five servers keep a value on their disks, and clients read and write it through majorities. The test in [`tests/register.rs`](tests/register.rs) runs it under every built-in fault, plus disk and connection failures in half the seeds each, and checks the history is linearizable.

## A spec

```rust
#[compio_sim::test]
fn the_register_is_linearizable_under_faults() -> TestSpec {
    TestSpec::new()
        .cluster(ClusterSpec::new().datacenters(1..=3).class("server", 3..=5, server))
        .workload(Clients::new())
        .knob("clients", 2..=4)
        .faults(
            Faults::random()
                .maybe(DiskFailures::new(), 0.5)
                .maybe(ConnectionFailures::new(), 0.5),
        )
        .duration(Duration::from_secs(30))
}
```

- `#[compio_sim::test]` on a `fn() -> TestSpec` builds a fresh spec for every seed (`COMPIO_SIM_SEED`, `COMPIO_SIM_SEEDS` and the other variables work as usual).
- `class(name, count, main)`: each process runs on a machine of its own named `<class>-<index>`, which resolves through DNS. `main` gets a `Member` (its class, index, name and peers) and runs again at every boot.
- `testers(name, count, main)` adds a class with the tester role: fault workloads never kill it or its machine, but network faults reach it. `Sim::client` processes are testers too.
- `knob(name, range)`: read with `cx.knob(name)` in a workload (`None` if undeclared), or `compio_sim::workload::knob(name)` in the cluster's code.

## Phases

1. The cluster boots.
2. **setup**: every workload's `setup`, concurrently.
3. **start**: every workload's `start` and every fault workload, for at most the duration. `buggify!` fires only here, and only in the seeds that drew it on. Loop while `cx.is_running()`, or let the future be dropped.
4. **quiescence**: faults stop. The network heals, each disk gets back the faults and capacity it had when setup ended (none, unless a workload set them in `setup`), and every machine and process that is down boots again.
5. **check**: every workload's `check`, which must finish within the liveness window (`TestSpec::liveness`, 60 s by default). A cluster that does not recover fails as "stuck", with a report of its processes and last events.

Workloads run outside any process and are never killed; `Group::outside()` names them for network faults. Fault decisions come from the seed's `faults` random stream and the drawn configuration from its `config` stream, so adding a draw in the code under test does not change them.

## Faults

| Fault workload | What it does |
|---|---|
| `Attrition` | Restarts processes, power-cycles machines (unsynced writes may be lost), takes datacenters down; never more than a class's `max_down` at once (a minority by default) |
| `Partitions` | Symmetric and one-way splits, isolated datacenters; TCP waits, datagrams are lost |
| `Clogging` | Clogs a link or a whole machine for a while, adds latency |
| `Resets` | Resets the TCP connections of a machine |
| `ConnectionFailures` | Breaks TCP connections at random, at a rate drawn per seed; a broken link refuses connects until it is repaired (not in `builtin`; add it with `.maybe(ConnectionFailures::new(), p)`) |
| `DatagramChaos` | UDP loss, duplication and reordering |
| `NatRebinding` | A node's UDP flows move to a new source port or address (not in `builtin`; add it with `.maybe(NatRebinding::new(), p)`) |
| `DiskFailures` | Failed fsyncs that drop dirty pages, latent read errors, slow operations, cancelled writes that land, an optional space limit |
| `ClockSkew` | Moves machine wall clocks (`SystemTime::now` in their processes) |

`Faults::random()` turns each built-in on for half the seeds; `with` and `maybe` add others. A fault workload is an ordinary `Workload`, so you can write your own. The same faults are functions for hand-written tests: `compio_sim::net::{partition, partition_oneway, heal, heal_all, clog, hold, release, add_latency, reset, set_tcp_failure, set_tcp_failure_between, set_udp_*, set_cancelled_accept_lands}`, `Disk::{set_faults, set_capacity, latent_error}` and `time::set_clock_skew`.

### Holding a link until something happens

A clog ends after a fixed time. To hold messages until a condition holds ("deliver this reply only after the leader changed"), hold the link and release it yourself:

```rust
use compio_sim::net::{self, Group, Protocol};

net::hold(client, leader);                  // or hold_oneway(from, to)
// ... the client sends its request; nothing between them is delivered ...
for m in net::in_flight(client, leader) {   // a snapshot: id, protocol, from/to machine,
    assert!(m.held);                        // source/destination address, len, sent
    if m.protocol == Protocol::Udp && m.len > 1000 {
        assert!(net::drop_held(m.id));      // lose one held datagram
    }
}
elect_new_leader().await;
net::release(client, leader);               // held messages leave now, in send order
```

Messages already on their way when the hold starts arrive as planned, as with a clog. On release each held message leaves with a fresh latency from the seed, after what is already on its link, so a stream's bytes stay in order. TCP segments can't be dropped (TCP would resend them); `net::reset` fails a connection instead. A partition comes first: what it drops or keeps is not held, and a link still partitioned at release keeps the released TCP segments and loses the released datagrams. `heal` ends partitions only; `heal_all` releases holds too. A killed process's FIN or RST waits behind its held data, as its kernel would send it; a machine that loses power loses what the holds kept from it. A hold never touches traffic within one machine, and nothing changes for seeds that don't hold.

### Connections that drop at random

`net::reset` breaks the connections you name. To exercise the code that handles a connection dropping mid-stream without writing a test for each spot, let connections break at random:

```rust
use compio_sim::net::{self, Group, TcpFailure};

// Every simulated run, from the start (or net::set_tcp_failure inside it):
builder.tcp_failure(TcpFailure::new().rate(0.001));
// One link only, with a repair window: once a segment breaks, connects
// across the link are refused for 1 to 5 s.
net::set_tcp_failure_between(
    Group::outside(),
    server,
    TcpFailure::new()
        .rate(0.01)
        .repair(Duration::from_secs(1), Duration::from_secs(5)),
);
```

Each TCP segment between two machines, data or a SYN, breaks with the rate, drawn from the seed as it is sent. A broken data segment is lost and both ends fail as after `net::reset`: the next read or write gets `ECONNRESET`, then reads return end of file and writes `EPIPE`, as on Linux. A broken SYN fails the connect with `ECONNREFUSED`. The link then stays broken, both ways, for the repair time: connects across it are refused and its data segments fail their connections. Loopback, Unix sockets and UDP never break; segments already on their way, held or partitioned arrive as planned. `heal_all` repairs every link and turns failures back to the builder's setting. A rate of zero (the default) draws nothing, so seeds replay unchanged.

`DiskFailures` is not in `Faults::random()`: a store that trusts its disk is right to break when the disk lies. The example survives failed fsyncs because a server that sees a disk error restarts itself and serves only what is durable.

To check that one process keeps what it acknowledged through a power loss, start smaller: the [crash-recovery](../crash-recovery/SKILL.md) skill tests a queue on disk, and shows the directory sync that is easy to forget.

## Checking

- **Linearizability**: record each client operation in a `History` with `invoke`, then `complete` it with its result. Drop the pending operation when the outcome is unknown (a timeout: it may still take effect), or `fail` it when it surely had no effect. `check_kv` checks key-value histories key by key; `check` takes any sequential `Model`.
- **Reachability**: `compio_sim::sometimes!(cond, "name")` records that a state was reached; `always!(cond, "name")` fails the run when false. Run a sweep with `COMPIO_SIM_COVERAGE=1` to print how often each was true and to fail if a `sometimes!` never was.

## Debugging a failure

A failure prints the seed, the replay command and the drawn configuration:

```text
compio-sim: workload `Clients` failed in the Check phase: history is not linearizable for key "r": ...
compio-sim: drawn configuration: datacenters: 3; processes: server x5; faults: [Attrition, Resets]; knobs: {clients: 3}; buggify: on
compio-sim: `the_register_is_linearizable_under_faults` failed with seed 0
```

Replay with `just sim-replay 0 the_register` under `--cfg compio_sim`. To see the checker catch a bug, change `quorum` in the example to wait for one answer instead of a majority: seed 0 fails at once.

The sweep found two real bugs in the first version of the example, both fixed in the code: a restarted server served a value it read back from the page cache without syncing it first, so an acknowledgement built on it could be lost on a power loss; and a client counted the empty reply of a server that crashed mid-request as an acknowledgement. Look for the same two mistakes in your own system.
