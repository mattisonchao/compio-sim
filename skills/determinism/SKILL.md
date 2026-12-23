---
name: determinism
description: Make a simulated test replay exactly from its seed, including std clocks, hash map order, rand, getrandom and TLS. Use when the determinism check (COMPIO_SIM_CHECK_DETERMINISM=1) fails, or when testing code that reads the clock or the OS random source directly.
---

# Determinism

A seed must produce the same run every time. `COMPIO_SIM_CHECK_DETERMINISM=1` runs each seed twice and compares the two traces (every time jump, random draw and `buggify!` decision, and every task wake and poll) and, with `--cfg compio_sim`, a hash of every UDP payload sent. The first difference is printed with what led to it:

```text
compio-sim: `my_test` is not deterministic with seed 0, at step 8: first run: wake task 1 on the root runtime; second run: wake task 3 on the root runtime
  first run: wake task 1 on the root runtime, in the future passed to block_on
  second run: wake task 3 on the root runtime, in the future passed to block_on
  runnable on the root runtime after it, first run: [1]
  runnable on the root runtime after it, second run: [3]
  before it, in both runs:
    step 6: poll task 1 on the root runtime, in the run loop
    step 7: poll task 2 on the root runtime, in the run loop
  after it, first run:
    step 9: wake task 2 on the root runtime, in the future passed to block_on
  after it, second run:
    step 9: wake task 2 on the root runtime, in the future passed to block_on
replay with COMPIO_SIM_SEED=0 COMPIO_SIM_CHECK_DETERMINISM=1 cargo test my_test
(built with --cfg compio_sim: keep the same RUSTFLAGS, or the replay runs no simulated test)
```

The check doubles the cost of a sweep. A divergence usually shows on any seed, so a long CI sweep can check a sample: `COMPIO_SIM_CHECK_DETERMINISM_SEEDS=8` (or `Config::check_determinism_seeds(8)`) checks the first 8 seeds and runs the rest once. Replaying one seed with `COMPIO_SIM_SEED` always checks it.

## Reading the report

- The first line names the first event where the runs differ. The two lines after it say, for each run, which task made that event (`task 3 on process 1, core 0`, `the future passed to block_on`, or `the run loop` for timers, I/O and the scheduler's own draws) and, for draws from `compio_sim::rand`, the file and line of the call.
- When the event is a wake or a poll, the report lists the tasks of that runtime woken and not yet polled after it, in the order they woke.
- A few events before the difference (the same in both runs) and after it (from each run) follow.
- Tasks are named by their key in their runtime's executor, which follows the order they were spawned in.

Wakes and polls go into the trace only under the check (`Builder::check_determinism`, which the runner sets), with `Scheduling::Random` (the default) or `Scheduling::Pct`, so a run without the check spends nothing on them. A trace recorded with the check has more events and another digest than one without. When you compare traces of simulations you build yourself, build them with `check_determinism(true)` and print `first.divergence_report(&second)`.

A split at a wake usually means code iterates something whose order the seed does not decide (a `HashMap` made before the simulation, see below), or state outside the simulation changed between the runs.

## What compio-sim controls for you

With `RUSTFLAGS="--cfg compio_sim"` on Linux, compio-sim replaces libc's clock and random functions while a simulation runs on the thread. Outside a simulation they forward to the real libc.

| Source | Inside a simulation |
|---|---|
| `std::time::Instant::now()` (`CLOCK_MONOTONIC`, `BOOTTIME`, coarse) | virtual time; equal to `compio::time::Instant::now()` |
| `std::time::SystemTime::now()` (`CLOCK_REALTIME`, `gettimeofday`, `time`) | `Builder::wall_clock` (2025-01-01 by default) plus virtual time |
| `getrandom`, `getentropy`, `syscall(SYS_getrandom)` | bytes from the seed, recorded as `Event::Entropy` |

So hash map iteration order, `RandomState`, `rand::rng()`, the `getrandom` crate, ring and aws-lc all follow the seed. A start-up self-test fails the run loudly if the standard library stops calling through libc.

Virtual time moves only between scheduler steps, so code that busy-waits on the clock without yielding, such as a crate that calibrates its clock on first use, would spin forever. Once one step has read the clock 100,000 times, each further read moves virtual time by 100 ns, so the wait ends; after 10,000,000 reads in one step, the read fails, `Instant::now()` panics out of the loop and the run fails with `Error::Livelock` (cause `LivelockCause::ClockSpin`). Code that reads the clock less often sees no difference. `Builder::clock_spin` changes the threshold, step and limit, or turns this off with `None`. A crate that caches such a calibration for the whole process spins only in the first run, so a seed that reaches it does not replay against an earlier run in the same process.

The runner runs every seed on a fresh thread. That matters because some state is made once per thread from the OS random source, such as `std`'s hash map keys and `rand`'s thread generator. On a fresh thread, that state is made inside the simulation. Test bodies must therefore be `Sync`.

Without `--cfg compio_sim`, only compio's own clock and `compio_sim::rand` are simulated.

## Hash maps and determinism

`std`'s `HashMap` and `HashSet` take their keys from the OS random source once per thread, then derive each new map's keys from a counter the thread keeps. A thread whose first map is made inside a simulation gets keys from the seed. A thread that made a map earlier, or already ran another simulation, keeps keys the seed did not decide, so two runs of a seed iterate their maps differently. If code iterates a map on a wake path, tasks then wake in a different order.

- Tests run by the runner (`#[compio_sim::test]`, `runner::run`) need nothing: every seed gets a fresh thread.
- A harness that builds simulations itself should build each on a fresh thread:

  ```rust
  let trace = compio_sim::on_fresh_thread(|| {
      let mut sim = compio_sim::Builder::new().seed(seed).build().unwrap();
      sim.block_on(run_cluster()).unwrap();
      sim.trace()
  });
  ```

- `Builder::build` warns once per thread when it finds keys made before the simulation (`--cfg compio_sim` on Linux). With `Builder::check_determinism(true)`, which the runner sets under `COMPIO_SIM_CHECK_DETERMINISM=1`, the run fails instead with `Error::StaleHashKeys`.
- A map that must iterate the same way on any thread can use a fixed hasher (`std::hash::BuildHasherDefault`) or a `BTreeMap`.

## `select!`

`futures::select!` (and futures' `shuffle`) and `tokio::select!` poll their branches in a random order. Both draw it from a generator that each thread seeds from a counter shared by the whole process, not from the simulation's seed. When two branches are ready in the same poll, the winner depends on how many threads used `select!` before: the determinism check can fail in a sweep, and a failing seed can run differently when replayed alone.

- Use `futures::select_biased!` (branches in the order written) or `futures::future::select` (its first future first) in code under simulation.
- `compio::time::timeout` polls its future before its deadline (compio-dst 0.19.2-dst.5.1). When the result and the deadline are ready in the same poll, it returns the result every time. A run then never takes the `Elapsed` path in that case: only a deadline that passes before the result gives `Elapsed`.
- `futures::future::select_all`, `select_ok`, `join!` and `FuturesUnordered` poll in a fixed order and need nothing.

## aws-lc (rustls, quinn)

aws-lc seeds itself from CPU timing jitter, which no simulation can replay. Build it to seed from `getrandom` instead, in `.cargo/config.toml`:

```toml
[env]
AWS_LC_SYS_NO_JITTER_ENTROPY = "1"
```

The start-up self-test checks for this. If the test binary still contains aws-lc's jitter collector, the first simulation fails with a message saying to set the variable and rebuild. A stripped binary is not checked.

On x86_64, that is not enough: aws-lc also mixes the CPU's `RDRAND` instruction into every draw. `RDRAND` is an instruction, not a libc call, so no simulation can seed it, and code that draws through aws-lc there does not replay (the determinism check fails, for example with "the two runs sent different UDP payloads"). On aarch64, aws-lc draws through `getrandom` and replays. For crypto in simulations, use ring, which draws through `getrandom` on every CPU: rustls's and quinn's `ring` features with `rustls::crypto::ring::default_provider()`, and rcgen's `ring` backend. When a test binary links aws-lc on an x86_64 CPU with `RDRAND`, the start-up self-test prints a warning saying so.

The first time a process uses aws-lc, it probes the random source. That one-time probe would land in whichever simulation runs first. Do it outside the simulation, on a thread of its own, because aws-lc also keeps a generator per thread:

```rust
static WARM_UP: std::sync::Once = std::sync::Once::new();
WARM_UP.call_once(|| {
    compio_sim::outside_simulation(|| {
        std::thread::spawn(|| { /* make a key pair, or any aws-lc call */ }).join().unwrap();
    });
});
```

## What still needs your help

- **Process-wide state made once.** A `static` or `OnceLock` filled during the first simulation is still filled during the second one. Fill it up front with `compio_sim::outside_simulation`, or make it a `process_local!` (see [buggify](../buggify/SKILL.md)). When it is a library's own lazy state that you cannot reach, turn on a warm-up run: `runner::Config::warm_up(true)`, or `COMPIO_SIM_WARM_UP=1`, runs the first seed once, its result ignored, before the seeds that count, so the state is made before the first compared run. Without it, the test that happens to run first in a test binary fails the check and the same test run alone may pass.
- **Seeds from thread ids.** `fastrand` (used by h3, for example) seeds itself from the clock and the `ThreadId`, which differs in every run. Seed it from the simulation: `fastrand::seed(compio_sim::rand::u64())`.
- **CPU-time clocks** (`CLOCK_PROCESS_CPUTIME_ID`, `CLOCK_THREAD_CPUTIME_ID`) and hardware counters (`rdtsc`, `cntvct`) stay real.
- **The environment.** On 0.4.x a program that reads `HOME`, `USER` or `TMPDIR` sees the host's values, shared by every simulated process; `HOME` does not exist on a simulated disk. Pass such values to the program yourself rather than reading them.
- **Free space.** On 0.4.x `statvfs` or `statfs` on a path reads the host's disk; to see the simulated disk's capacity and free space, call `fstatvfs` or `fstatfs` on an open file.
- **Process ids.** On 0.4.x `getpid` (`std::process::id()`) is the test binary's pid, shared by every simulated process and different in every run; don't use it to name files or to check whether an earlier instance is alive.
- **File watching.** On 0.4.x `inotify` (the `notify` crate) watches the host's file system: a watch on a simulated path fails with `ENOENT`, or watches the host's directory of the same name and never sees simulated changes. Trigger reloads from the test instead.
- **The working directory.** On 0.4.x `std::env::current_dir()` returns the host's working directory while compio resolves relative paths from the simulated `/`, and `set_current_dir` changes the directory of the whole test process (#338); use absolute paths, or relative ones only, and don't change directory.
- **CPU count.** On 0.4.x `std::thread::available_parallelism()` fails the run with an `open` escape on `/proc/self/cgroup` (allowed, it gives the host's count), and `sysconf(_SC_NPROCESSORS_ONLN)` gives the host's count silently, whatever `process::Builder::cores` says (#340); pass the core count to the program yourself.
- **Reverse lookups.** On 0.4.x `getnameinfo` asks the host's resolver about simulated addresses: a machine's address comes back numeric, or as whatever the host's `/etc/hosts` or DNS says (#341); log and compare peers by address instead.
- **Exiting.** On 0.4.x `std::process::exit` in a simulated process ends the whole test binary, every other process and seed with it (#342); return from the process's `main` instead.
- **Static or musl binaries**, and code that issues the system call itself, bypass libc and are not covered.
