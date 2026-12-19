---
name: buggify
description: Inject rare but legal behaviour into library code with buggify!, and keep per-process state with process_local! so simulated crashes lose it. Use when hardening code for simulation testing or when state leaks across simulated process restarts.
---

# buggify! and process_local!

Both live in `compio-sim-buggify`, a tiny crate without dependencies. Library code can depend on it directly; compio-sim stays a dev-dependency. Without `--cfg compio_sim` it compiles away. compio-sim re-exports both macros.

```toml
[dependencies]
compio-sim-buggify = { git = "https://github.com/mattisonchao/compio-sim" }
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
- Outside a simulation, or without the cfg, `buggify!` is `false`.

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
