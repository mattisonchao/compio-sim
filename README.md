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

Early development; not yet on crates.io. Time and randomness are always simulated. With `RUSTFLAGS="--cfg compio_sim"` (Linux), sockets and files run on an in-memory network and disk; without it, I/O still uses the kernel. QUIC and HTTP/3 (compio-quic) run on the simulated network, with seeded UDP loss. On Linux it also replaces libc's clocks and random source, so `std` clocks, hash maps, `rand` and TLS replay from the seed, and it reports calls that go around compio to the real machine. `buggify!` and `process_local!` come in the small `compio-sim-buggify` crate. Tests use `#[compio_sim::test]`, replay a seed with `COMPIO_SIM_SEED=<n>` and check that a run replays with `COMPIO_SIM_CHECK_DETERMINISM=1`.

### Compatibility

Each compio-sim version works with one compio version. Your code must use that same compio, because a second copy of compio would not see the simulated clock.

| compio-sim | compio |
|---|---|
| 0.1 | git `mattisonchao/compio` at `6769f4a0` (branch `dst`: upstream master with the simulation hooks) |

Recent stable Rust (follows compio). Linux (io_uring or polling) and macOS.

### Install

```toml
[dependencies]
compio = { git = "https://github.com/mattisonchao/compio", rev = "8877a044ddbfe6571ac8314dd3df14a6e09fc8e2", features = ["time"] }

[dev-dependencies]
compio-sim = { git = "https://github.com/mattisonchao/compio-sim" }
```

Next, [getting started](skills/getting-started/SKILL.md) walks through a first test, replaying a seed and the determinism check.

### Contributing

Issues and pull requests are welcome. Run `just check` before sending a change; it runs formatting, clippy, the tests and the docs build on both of compio's drivers. The development rules are in [AGENTS.md](AGENTS.md).

### License

Licensed under the [MIT License](LICENSE).

[compio]: https://github.com/compio-rs/compio
