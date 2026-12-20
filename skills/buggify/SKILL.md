---
name: buggify
description: Inject rare but legal behaviour into library code with buggify!, force named failpoints on, off or with a value from a test, and keep per-process state with process_local! so simulated crashes lose it. Use when hardening code for simulation testing, when replacing a failpoint registry, or when state leaks across simulated process restarts.
---

# buggify! and process_local!

Both live in `compio-sim-buggify`, a tiny crate without dependencies. Library code can depend on it directly; compio-sim stays a dev-dependency. Without `--cfg compio_sim` it compiles away. compio-sim re-exports both macros.

```toml
[dependencies]
compio-sim-buggify = "0.2.0"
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

- A force overrides the seed's choice for the site, and also the `TestSpec` switch that keeps `buggify!` off outside the start phase.
- Forces last until the simulation ends. Each force is recorded in the trace (`Event::BuggifyForce`).
- A forced name that no site reached by the end of the run fails it: `forced site "x" never reached`. Call `buggify::allow_unreached()` (or `Builder::buggify_allow_unreached(true)`) when that is expected.
- `value::<T>(name)` is `None` when nothing was forced, outside a simulation, and without the cfg. It panics if the forced value is not a `T`.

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
