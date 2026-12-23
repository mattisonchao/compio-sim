---
name: getting-started
description: Add compio-sim to a compio project, write a test that runs under virtual time with seeded randomness, replay a failing seed and check that a test is deterministic. Use when writing or debugging a simulated test.
---

# Getting started

compio-sim runs your compio code on a runtime whose clock is virtual. When nothing can run, time jumps straight to the next timer, so a test that waits an hour finishes in microseconds. Every random choice comes from one generator, seeded per run. A failing seed therefore fails again the same way when you replay it.

## Install

compio-sim depends on one exact compio source, and your code must use that same compio. With two copies of compio, your timers would not register with the simulated runtime. For compio-sim 0.4.12, that is `compio-dst` 0.19.2-dst.5: compio 0.19.2 with the simulation hooks, an interim fork until they are released in compio. Its library is named `compio`, so take it under `--cfg compio_sim` and the upstream release otherwise, and the code stays the same:

```toml
[target.'cfg(not(compio_sim))'.dependencies]
compio = { version = "0.19.2", features = ["time"] }

[target.'cfg(compio_sim)'.dependencies]
compio = { package = "compio-dst", version = "=0.19.2-dst.5", features = ["time"] }

[target.'cfg(compio_sim)'.dev-dependencies]
compio-sim = "0.4.12"
```

Then run the tests with `RUSTFLAGS="--cfg compio_sim" RUSTDOCFLAGS="--cfg compio_sim"`. Start each test file that uses compio-sim with `#![cfg(compio_sim)]`, so that a plain `cargo test` still builds; library code that calls compio-sim itself takes it under `dependencies` instead. To use compio-sim without the cfg too (virtual time and seeded randomness only, real I/O), depend on `compio-dst` and compio-sim unconditionally instead, as this folder's example does: its tests then need no gate.

If a test panics with `not in a compio runtime`, the code it runs uses a second copy of compio (the upstream release beside `compio-dst`, often through another dependency): `cargo tree -i compio` shows which crate pulls it in.

The `macros` feature (on by default) provides `#[compio_sim::test]`. By default compio-sim uses compio's io_uring driver; for the polling driver, set `default-features = false, features = ["macros", "polling"]`.

## Write a test

The example in this folder retries an operation with exponential backoff and jitter ([`src/retry.rs`](src/retry.rs)). The test in [`tests/retry.rs`](tests/retry.rs) draws the jitter from the simulation:

```rust
fn jitter(_attempt: u32) -> Duration {
    Duration::from_millis(compio_sim::rand::below(100))
}

#[compio_sim::test]
async fn gives_up_after_the_last_attempt() {
    let calls = Cell::new(0);
    let result: Result<(), &str> = retry(5, Duration::from_secs(1), jitter, || async {
        calls.set(calls.get() + 1);
        Err("down")
    })
    .await;

    assert_eq!(result, Err("down"));
    assert_eq!(calls.get(), 5);
    // 1 + 2 + 4 + 8 seconds of backoff, plus up to 99 ms of jitter each.
    let waited = compio_sim::time::elapsed();
    assert!(waited >= Duration::from_secs(15), "{waited:?}");
}
```

The attribute runs the body once for each seed. Inside it, compio's own time API — `sleep`, `timeout`, `interval` and `Instant::now` — follows the virtual clock. `compio_sim::rand` provides `u64`, `below`, `range`, `f64`, `chance`, `fill`, `shuffle` and `choose`. The body may return `()` or `Result<(), E>`.

## How a run proceeds

```mermaid
flowchart TD
  poll["poll the test body and every ready task"] --> ready{"anything ready?"}
  ready -- yes --> poll
  ready -- no --> timer{"a timer pending?"}
  timer -- yes --> jump["jump virtual time to the earliest deadline"] --> poll
  timer -- no --> io{"real I/O finished within 100 ms?"}
  io -- yes --> poll
  io -- no --> deadlock["fail: deadlock"]
```

Every time jump and every random draw is recorded in the run's trace.

## Seeds, replay and determinism

| Variable | Effect |
|---|---|
| `COMPIO_SIM_SEEDS=<n>` | Run `n` seeds (default 4) |
| `COMPIO_SIM_FIRST_SEED=<n>` | Start the seeds at `n` (default 0) |
| `COMPIO_SIM_SEED=<n>` | Run seed `n` alone |
| `COMPIO_SIM_CHECK_DETERMINISM=1` | Run each seed twice and fail at the first event where the traces differ |
| `COMPIO_SIM_CHECK_DETERMINISM_SEEDS=<n>` | With the check on, check only the first `n` seeds and run the rest once (a single `SEED` is always checked) |
| `COMPIO_SIM_JOBS=<n>` | Run up to `n` seeds of a test at once, `0` for one per CPU (default 1) |
| `COMPIO_SIM_REPORT=<dir>` | Append each passing sweep's seeds and coverage as a JSON line to `<dir>/<test binary>.jsonl` |
| `COMPIO_SIM_COVERAGE=1` | Print the coverage of `sometimes!`, `always!` and `buggify!` after the seeds, and fail if a `sometimes!` was reached but never true |
| `COMPIO_SIM_WARM_UP=1` | Run the first seed once more before the others, its result ignored, so that state a library makes once per process exists before the compared runs (see [determinism](../determinism/SKILL.md)) |
| `COMPIO_SIM_NET_LOG=1` | With `--cfg compio_sim`, print every message of the simulated network to stderr (see [determinism](../determinism/SKILL.md)) |

By default a test runs its seeds one after another, so on a machine with few CPUs a long sweep ends with one long test running alone. `COMPIO_SIM_JOBS=0` runs a test's seeds on several threads at once instead; seeds still replay exactly, and a failing sweep still reports the lowest seed that failed. The seeds of all the tests running at once share the limit. Seeds then run in any order and at the same time, so a test that reaches real files or ports by a fixed name (see [escapes](../escapes/SKILL.md)) must name them per seed first. With `--cfg compio_sim` each simulated socket holds a real placeholder fd (a pipe), so many seeds at once of a test with many connections can pass a soft limit of 1024 open files and fail with `EMFILE`; raise it with `ulimit -Sn "$(ulimit -Hn)"`, as `just sim-test` does.

When a seed fails, the test prints that seed and the command that replays it:

```text
compio-sim: `gives_up_after_the_last_attempt` failed with seed 17
replay with COMPIO_SIM_SEED=17 cargo test gives_up_after_the_last_attempt
```

A project with its own variable names reads them with `Config::from_env_with_prefix`, and the replay line names the same variables. To replay some other way, give `Config::replay_hint` the line to print:

```rust
use compio_sim::runner::Config;

// Reads MYAPP_SIM_SEED, MYAPP_SIM_SEEDS, MYAPP_SIM_FIRST_SEED,
// MYAPP_SIM_CHECK_DETERMINISM, MYAPP_SIM_CHECK_DETERMINISM_SEEDS,
// MYAPP_SIM_COVERAGE, MYAPP_SIM_JOBS, MYAPP_SIM_REPORT and
// MYAPP_SIM_WARM_UP, and prints
// `replay with MYAPP_SIM_SEED=7 cargo test <name>` when seed 7 fails.
let config = Config::from_env_with_prefix("MYAPP_SIM");

// Or print a line of your own.
let config = config.replay_hint(|seed, test| format!("replay with just sim-replay {seed} {test}"));
config.run("leader_moves", || async { /* ... */ });
```

The fields `config.seeds`, `config.check_determinism` and `config.check_determinism_seeds` show what the environment selected. `Config::run_once(name, body)` runs a body once, under the first of those seeds, and returns its value; a failure prints the same replay line as a sweep.

Settings every test of a project shares go in `Config::configure`, which adjusts each seed's `Builder` before the test's own `Test::configure`, so a test can still override them:

```rust
let config = Config::from_env_with_prefix("MYAPP_SIM").configure(|builder| {
    builder.time_limit(Duration::from_secs(600));
});
```

`Config::run` and `Config::run_test` return a `Sweep`: the seeds that ran and the coverage report they added up to (each `sometimes!`, `always!` and `buggify!` failpoint, with how often it was reached and true or fired). For a CI summary, `COMPIO_SIM_REPORT=<dir>` (or `Config::report_dir`) appends one JSON line per passing sweep to a file in `<dir>`, without printing anything or turning on the coverage check.

In this repository, `just sim-test 1000` runs 1000 seeds with the determinism check, each test's seeds in parallel under `--cfg compio_sim`, built with the optimized `sim` profile; `just sim-replay 17 gives_up` replays one seed with the same build.

If the determinism check fails, the test reads something the simulation does not control. Typical causes are `std::time::Instant`, `SystemTime`, a thread-local RNG, `HashMap` iteration order, or state left over from an earlier run. The message names the first step where the two runs differ.

## Without the attribute

`Builder` and `Sim` drive a simulation by hand:

```rust
let mut sim = compio_sim::Builder::new().seed(7).build()?;
let nap = sim.enter(|| compio::time::sleep(Duration::from_secs(5)));
sim.block_on(nap)?;
assert_eq!(sim.elapsed(), Duration::from_secs(5));
let digest = sim.trace().digest(); // the same for every run of seed 7
```

compio sets up some futures, such as `sleep`, when they are created, so create them inside `sim.enter(..)` or inside an `async` block passed to `block_on`. `runner::Test` lets a test configure its `Builder` and call `block_on` several times, and `runner::Config` runs such a test over a range of seeds.

`block_on` returns `Error::Deadlock` when the body is pending, no task can run and no timer is pending. It returns `Error::TimeLimit`, naming the seed and the limit, once virtual time would pass `Builder::time_limit`: an hour by default, so a seed stuck in a timer loop fails instead of spinning forever. Raise the limit for a test that runs longer, or turn it off with `Builder::time_limit(None)`. It returns `Error::Livelock` after 5,000,000 steps without virtual time moving, when tasks keep waking each other and never wait; `Builder::livelock_limit` changes the count or turns the check off. A busy-wait on the clock that never ends fails with `Error::Livelock` too; see the determinism skill.

## Crates written for futures or tokio

Crates such as h2 or hyper read and write through the `futures` or `tokio` I/O traits, not compio's. Bridge a compio stream with compio's `io-compat` feature (`compio::io::compat::AsyncStream`, the futures traits) and `tokio-util`'s `compat` feature (the tokio traits). `AsyncStream` is not `Unpin`, so pin it. hyper wants its own I/O traits (`hyper_util::rt::TokioIo`, with hyper-util's `tokio` feature) and an executor for its connection tasks, which can spawn on compio:

```rust
use std::future::Future;
use std::pin::Pin;

use compio::io::compat::AsyncStream;
use compio::net::TcpStream;
use tokio_util::compat::FuturesAsyncReadCompatExt;

fn tokio_io(stream: TcpStream) -> Pin<Box<impl tokio::io::AsyncRead + tokio::io::AsyncWrite>> {
    Box::pin(AsyncStream::new(stream).compat())
}

/// Runs hyper's connection tasks on compio: no `Send` needed.
#[derive(Clone, Copy)]
struct Local;

impl<F: Future + 'static> hyper::rt::Executor<F> for Local {
    fn execute(&self, task: F) {
        compio::runtime::spawn(async move {
            task.await;
        })
        .detach();
    }
}

async fn h2_client(
    stream: TcpStream,
) -> Result<h2::client::SendRequest<compio::bytes::Bytes>, h2::Error> {
    let (send, connection) = h2::client::handshake(tokio_io(stream)).await?;
    compio::runtime::spawn(async move {
        let _ = connection.await;
    })
    .detach();
    Ok(send)
}

async fn hyper_client(
    stream: TcpStream,
) -> hyper::Result<
    hyper::client::conn::http2::SendRequest<http_body_util::Full<compio::bytes::Bytes>>,
> {
    let io = hyper_util::rt::TokioIo::new(tokio_io(stream));
    let (send, connection) = hyper::client::conn::http2::handshake(Local, io).await?;
    compio::runtime::spawn(async move {
        let _ = connection.await;
    })
    .detach();
    Ok(send)
}
```

This code is built and run by `tests/http.rs` in this skill's crate: a request over h2 and one over hyper between two simulated machines, with the same trace for two runs of a seed. h2 0.4.21, hyper 1.13.1 (HTTP/2, with hyper-util 0.1.22 and tokio-util 0.7.20) and tracing-subscriber 0.3.24 were checked this way under network faults: their runs, and their TRACE logs with timestamps, replay from the seed.

## What the simulation controls

Without `--cfg compio_sim`, the simulation controls only time and randomness: sockets, files, `spawn_blocking` and other threads still use the kernel and real time. The simulation waits up to `Builder::io_grace` (100 ms) of real time for them before it reports a deadlock. Tests that use them run, but are not guaranteed to replay from their seed.

With `--cfg compio_sim`, a `spawn_blocking` closure runs on the simulation thread instead, after the runtime's driver poll and outside of the driver, so it replays. It may submit operations, such as another `spawn_blocking`, and spawn tasks; they run once it returns. It must not wait on anything the simulation produces (a channel, a socket's peer, a timer), since no other task runs and virtual time stands still until it returns, and it must not cancel its own `spawn_blocking` task.
