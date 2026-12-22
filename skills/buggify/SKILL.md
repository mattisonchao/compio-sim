---
name: buggify
description: Inject rare but legal behaviour into library code with buggify!, force named failpoints on, off or with a value from a test, pause code at named barriers and resume it from a test, keep per-process state with process_local! so simulated crashes lose it, and per-core state with core_local! so simulated cores do not share a thread_local!. Use when hardening code for simulation testing, when replacing a failpoint registry, when state leaks across simulated process restarts, or when a per-thread registry is shared by simulated cores.
---

# buggify!, barriers, process_local! and core_local!

All of them live in `compio-sim-buggify`, a tiny crate without dependencies. Library code can depend on it directly; compio-sim stays a dev-dependency. Without `--cfg compio_sim` it compiles away. compio-sim re-exports the macros.

```toml
[dependencies]
compio-sim-buggify = "0.4.11"
```

## buggify!

`buggify!()` marks a place where the code may take an unusual path that is still legal. That path is often where bugs hide:

```rust
use compio_sim_buggify::buggify;

let batch = if buggify!() { 1 } else { 128 };          // tiny batches
if buggify!(0.01) { return Err(Error::Retry); }        // rare spurious retry
```

- In a simulation, the first time a site is reached, it is enabled with probability 1/4. Different seeds therefore exercise different sets of sites.
- An enabled site fires with probability 1/4 each time, or with the probability given.
- Both choices come from the seed and are recorded in the trace (`Event::BuggifySite`, `Event::Buggify`), so a failing seed replays.
- Outside a simulation, or without the cfg, `buggify!` is `false` and its arguments are never evaluated.

## Named failpoints

Give a site a name to make it a failpoint that a test can force:

```rust
if buggify!(name = "wal-read-next") { /* .. */ }           // fires with probability 1/4 when enabled
if buggify!(name = "wal-read-next", p = 0.01) { /* .. */ } // with probability 1/100
```

- Sites that share a name are one failpoint: they are enabled together.
- The trace and the coverage report show the name instead of `file:line:column`.
- A test forces a name for the simulation it runs in, either inside it or on the `Builder` before it starts:

| Inside the simulation | On the `Builder` | Effect |
|---|---|---|
| `buggify::force(name)` | `buggify_force(name)` | every site of the name fires each time |
| `buggify::force_with(name, p)` | `buggify_force_with(name, p)` | fires with probability `p` |
| `buggify::disable(name)` | `buggify_disable(name)` | never fires |
| `buggify::force_value(name, v)` | `buggify_force_value(name, v)` | `compio_sim_buggify::value::<T>(name)` returns a clone of `v` |
| `buggify::unforce(name)` | `buggify_unforce(name)` | removes the forces above: the sites act as written again |

- A force overrides the seed's choice for the site, and also the `TestSpec` switch that keeps `buggify!` off outside the start phase.
- Forces last until the simulation ends. Each force is recorded in the trace (`Event::BuggifyForce`).
- A forced name that no site reached by the end of the run fails it: `forced site "x" never reached`. Call `buggify::allow_unreached()` (or `Builder::buggify_allow_unreached(true)`) when that is expected.
- `value::<T>(name)` is `None` when nothing was forced, outside a simulation, and without the cfg. It panics if the forced value is not a `T`.

### Sites that are off unless forced

A site that should only ever fire in the tests that ask for it is written with `off`:

```rust
if buggify!(name = "disk-full", off) { /* .. */ }

// The caller decides when it fires, here from a forced value; the coverage
// report counts the fires.
let delay = value::<Duration>("advertise-delay");
if buggify!(name = "advertise-delay", off, fired = delay.is_some()) { /* .. */ }
```

- An `off` site never draws from the seed, so adding one (or a site with `p = 0`) leaves every existing seed's run, and its trace, exactly as it was.
- It fires when its name is forced, with the force's probability. With `fired = expr` it otherwise fires when `expr` is true; without the cfg `expr` is not evaluated.
- The coverage report counts how often it was reached and fired.

### Migrating from a failpoint registry

A failpoint registry keeps named switches that tests flip at run time. Each failpoint becomes a named `buggify!` site, and the value the registry handed out becomes a forced value. For example, a commit-advertisement delay, a key-value store iterator error and a WAL read error:

```rust
use std::io;
use std::time::Duration;

use compio_sim_buggify::{buggify, value};

// Before: `if let Some(d) = failpoints.get("commit-advertise-delay") { sleep(d).await }`
if let Some(delay) = value::<Duration>("commit-advertise-delay") {
    compio::time::sleep(delay).await;
}

// Before: `failpoints.check("kvstore-iter-next")?`
if buggify!(name = "kvstore-iter-next", p = 0.001) {
    let kind = value("kvstore-iter-next").unwrap_or(io::ErrorKind::Other);
    return Err(io::Error::from(kind).into());
}

// Before: `failpoints.check("wal-read-next")?`
if buggify!(name = "wal-read-next", p = 0.001) {
    let kind = value("wal-read-next").unwrap_or(io::ErrorKind::UnexpectedEof);
    return Err(io::Error::from(kind).into());
}
```

The test that used to enable the failpoints forces them instead:

```rust
use compio_sim::buggify;

#[compio_sim::test]
async fn reader_survives_a_failed_wal_read() {
    buggify::force_value("commit-advertise-delay", Duration::from_millis(200));
    buggify::force("wal-read-next");
    buggify::force_value("wal-read-next", io::ErrorKind::UnexpectedEof);
    buggify::disable("kvstore-iter-next");
    // .. run the scenario and check the outcome ..
}
```

Unlike a registry, the sites still fire on their own in other seeds, so the same code paths get random coverage in every sweep. In a `TestSpec`, force on the builder: `.configure(|b| { b.buggify_force("wal-read-next"); })`.

## Barriers

A failpoint changes what the code does. A barrier only stops it, so a test can line up a race on purpose: pause the system "after the log append, before the ack", look at it, then let it go on. Mark the point in the code under test:

```rust
async fn append(&self, entry: Entry) -> io::Result<()> {
    self.log.append(&entry).await?;
    compio_sim_buggify::barrier("after-append").await?;
    self.ack(entry).await
}
```

In the test, register a barrier of that name, wait for a task to reach it, check the state while it is paused, and resume it. You can also fail it (its `barrier` call returns your error) or let it go on after a delay:

```rust
use compio_sim::barrier::Barrier;

#[compio_sim::test]
async fn a_leader_change_between_append_and_ack() {
    let barrier = Barrier::new("after-append");
    // .. start the cluster and send a write ..
    let paused = barrier.wait().await;
    assert_eq!(paused.process(), Some(leader));
    // .. partition the leader, elect another, check what clients see ..
    paused.resume(); // or paused.fail(err), or paused.resume_after(delay)
}
```

- Tasks reach a barrier, and `wait` hands them out, in the order the seed's schedule runs them, so the test replays like any other. Several tasks can wait at one barrier at once, each with its own `Paused`.
- `barrier` returns `Ok(())` at once when no barrier of its name is registered, outside a simulation, and without `--cfg compio_sim`. It draws nothing and wakes nothing, so adding barriers to library code leaves every seed's run unchanged.
- Dropping a `Paused` resumes its task. Dropping the `Barrier` unregisters it and resumes the tasks paused there that `wait` has not handed out.
- A barrier that no task reaches never fires: wrap `wait` in `compio::time::timeout`, and check `Barrier::reached()`.

## process_local!

All simulated processes share one OS thread. A plain `static` is therefore shared by every process and survives a simulated crash, which a real process would not. Put per-process state in a `process_local!`:

```rust
compio_sim_buggify::process_local! {
    static REGISTRY: std::sync::Mutex<Vec<Peer>> = Default::default();
}

REGISTRY.with(|r| r.lock().unwrap().push(peer));
```

- In a simulation, each process incarnation gets its own value, made on first use. `process::kill` drops it, so a restart starts fresh.
- Code outside any process (the test's root future) gets one value per simulation.
- Without the cfg, or outside a simulation, it is a plain static, made lazily.
- The value type must be `Send + Sync + 'static`, as for any static.

## core_local!

Every core of every simulated process runs on the same OS thread, so a `thread_local!` is shared by all of them. On a real machine each core's thread has its own value. A per-thread registry (a connection pool, a cache, the receivers of a thread-per-core server) then behaves differently in a simulation, and bugs where one core touches another core's state can't show up. Declare it with `core_local!` instead; the syntax is that of `thread_local!`.

Switching a connection pool over is a one-line change. Before:

```rust
thread_local! {
    static POOL: RefCell<BTreeMap<SocketAddr, Vec<TcpStream>>> = RefCell::new(BTreeMap::new());
}
```

After:

```rust
compio_sim_buggify::core_local! {
    static POOL: RefCell<BTreeMap<SocketAddr, Vec<TcpStream>>> = RefCell::new(BTreeMap::new());
}

// Unchanged call sites.
let idle = POOL.with(|pool| pool.borrow_mut().get_mut(&peer).and_then(Vec::pop));
```

- In a simulation with `--cfg compio_sim`, each core of each process incarnation gets its own value, made on first use: a value set on core 0 isn't seen on core 1 of the same process, or by any other process or machine. `process::kill` drops the values of every core, so a restart starts fresh.
- Code outside any process (the test's root future) gets one value per simulation. A lifecycle callback about a process sees the values of its core 0, where `main` runs.
- Without the cfg, or outside a simulation, the static is the `thread_local!` it declares, with the same semantics, so production builds pay nothing.
- The value need not be `Send` or `Sync`: `Rc`, `RefCell` and `Cell` are fine. Read it with `with`; for `Cell` and `RefCell` values that is `POOL.with(|p| p.borrow_mut()...)` instead of `thread_local!`'s `with_borrow_mut` shorthands.
- State shared by all cores of a process, like a process-wide registry behind a lock, is a `process_local!` instead.
