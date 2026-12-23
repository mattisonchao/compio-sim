<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="assets/logo-dark.svg">
    <img src="assets/logo.svg" width="160" alt="compio-sim logo: a die showing one, two and three">
  </picture>
</p>

<h2 align="center">compio-sim</h2>

Deterministic simulation testing for [compio].

<p align="center">
  <a href="skills/README.md">Skills</a> | <a href="skills/getting-started/SKILL.md">Getting started</a> | <a href="https://github.com/mattisonchao/compio-sim/releases">Releases</a>
</p>

### Why compio-sim

Bugs in async systems usually depend on timing: a timeout that fires just before a reply arrives, or a retry that overlaps a restart. Tests running on real time rarely hit those cases, and when one fails it is hard to make it fail again.

compio-sim runs a compio program in one thread under a seed. Time is virtual, so an hour of timeouts takes microseconds. Every random choice is drawn from one seeded generator, so a seed always produces the same run. Each run records a trace of its time jumps and random draws. Running a seed twice and comparing the traces shows whether a test is deterministic, and if it is not, which step differs first.

```rust
#[compio_sim::test]
async fn reply_beats_the_timeout() {
    // The server answers within 150 ms; the client gives up after 100 ms.
    let reply = async {
        compio::time::sleep(Duration::from_millis(compio_sim::rand::below(150))).await;
        "pong"
    };
    let answer = compio::time::timeout(Duration::from_millis(100), reply).await;
    assert_eq!(answer.ok(), Some("pong")); // fails on the seeds where the reply is late
}
```

```text
COMPIO_SIM_SEEDS=1000 cargo test                      # 1000 seeds; a failure prints its seed
COMPIO_SIM_SEED=2 cargo test reply_beats_the_timeout  # replay seed 2, exactly as it failed
COMPIO_SIM_CHECK_DETERMINISM=1 cargo test             # run each seed twice, compare traces
```

### Status

Early development. Until compio ships the simulation hooks, releases run on `compio-dst`, compio with the hooks ([compio-rs/compio#1217](https://github.com/compio-rs/compio/issues/1217)). Time and randomness are always simulated. With `RUSTFLAGS="--cfg compio_sim"` (Linux), sockets and files run on an in-memory network and disk; without it, I/O still uses the kernel. QUIC and HTTP/3 (compio-quic) run on the simulated network, with seeded UDP loss. On Linux it also replaces libc's clocks and random source, so `std` clocks, hash maps, `rand` and TLS replay from the seed, and it reports calls that go around compio to the real machine. `buggify!`, `process_local!` and `core_local!` come in the small `compio-sim-buggify` crate. Tests use `#[compio_sim::test]`, replay a seed with `COMPIO_SIM_SEED=<n>` and check that a run replays with `COMPIO_SIM_CHECK_DETERMINISM=1`.

### Failpoints

`buggify!` sites can carry a name, which makes them failpoints that a test forces on, off or with a value, in place of a failpoint registry. A WAL read error that a registry used to inject:

```rust
// In the library (depends on compio-sim-buggify only).
if buggify!(name = "wal-read-next", p = 0.001) {
    let kind = compio_sim_buggify::value("wal-read-next").unwrap_or(io::ErrorKind::Other);
    return Err(io::Error::from(kind));
}

// In the test.
compio_sim::buggify::force("wal-read-next");
compio_sim::buggify::force_value("wal-read-next", io::ErrorKind::UnexpectedEof);
```

A forced failpoint fires even where `buggify!` is otherwise off, each force is in the trace, and a forced name that the run never reaches fails it. In other seeds the site still fires at random. The [buggify skill](skills/buggify/SKILL.md) has the rest, with a full migration example.

### Compatibility

Each compio-sim version works with one compio version. Your code must use that same compio, because a second copy of compio would not see the simulated clock.

| compio-sim | compio |
|---|---|
| 0.5.0 | `compio-dst` =0.19.2-dst.6: compio 0.19.2 with the simulation hooks, under the library name `compio` |
| 0.4.13 | `compio-dst` =0.19.2-dst.5.1: compio 0.19.2 with the simulation hooks, under the library name `compio` |
| 0.4.6 to 0.4.12 | `compio-dst` =0.19.2-dst.5: compio 0.19.2 with the simulation hooks, under the library name `compio` |
| 0.4.2 to 0.4.5 | `compio-dst` =0.19.2-dst.4: compio 0.19.2 with the simulation hooks, under the library name `compio` |
| 0.4.0 | `compio-dst` =0.19.2-dst.3: compio 0.19.2 with the simulation hooks, under the library name `compio` |
| 0.3.0 to 0.3.2 | `compio-dst` =0.19.2-dst.2: compio 0.19.2 with the simulation hooks, under the library name `compio` |
| 0.2.0 to 0.2.2 | `compio-dst` =0.19.2-dst.1: compio 0.19.2 with the simulation hooks, under the library name `compio` |
| 0.1.0 | `compio-dst` =0.19.2-dst.1: compio 0.19.2 with the simulation hooks, under the library name `compio` |

Recent stable Rust (follows compio). Linux (io_uring or polling) and macOS.

### Install

Use compio-sim and `compio-dst` only under `--cfg compio_sim`, and the compio release they fork otherwise. Both libraries are named `compio`, so the code is the same either way:

```toml
[target.'cfg(not(compio_sim))'.dependencies]
compio = { version = "0.19.2", features = ["time"] }

[target.'cfg(compio_sim)'.dependencies]
compio = { package = "compio-dst", version = "=0.19.2-dst.5.1", features = ["time"] }

[target.'cfg(compio_sim)'.dev-dependencies]
compio-sim = "0.4.13"

[lints.rust]
unexpected_cfgs = { level = "warn", check-cfg = ['cfg(compio_sim)'] }
```

Run the simulated tests with `RUSTFLAGS="--cfg compio_sim" RUSTDOCFLAGS="--cfg compio_sim" cargo test`. Start each test file that uses compio-sim with `#![cfg(compio_sim)]`, so that a plain `cargo test` still builds; library code that calls compio-sim itself takes it under `dependencies` instead. A library's `buggify!` sites need `compio-sim-buggify` at the version compio-sim uses: a site built against another version belongs to a crate the simulation does not know, so it never fires. In a workspace, declare both `compio` and `compio-dst` in `[workspace.dependencies]`, and give each member `compio-dst = { workspace = true }` under `cfg(compio_sim)`: the dependency is still called `compio` in the code. A crate must not see both: a second compio would not see the simulated clock.

Next, [getting started](skills/getting-started/SKILL.md) walks through a first test, replaying a seed and the determinism check.

### Contributing

Issues and pull requests are welcome. Run `just check` before sending a change; it runs formatting, clippy, the tests and the docs build on both of compio's drivers. The development rules are in [AGENTS.md](AGENTS.md).

### License

Licensed under the [Apache License, Version 2.0](LICENSE). See [NOTICE](NOTICE).

[compio]: https://github.com/compio-rs/compio
