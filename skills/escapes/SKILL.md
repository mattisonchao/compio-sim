---
name: escapes
description: Find code that goes around compio to the real machine during a simulated test (std::fs, std::net, threads, DNS, sleeps), and allow or silence it. Use when a run fails with an escape, or when porting code to compio-sim.
---

# Escapes

With `RUSTFLAGS="--cfg compio_sim"` on Linux, compio's sockets and files run on the simulated world. Code that goes around compio would still reach the kernel and make the run depend on the machine. While a simulation runs on the thread, these libc calls are caught:

| Call | Made by, for example |
|---|---|
| `socket`, `socketpair`, `bind`, `connect` | `std::net`, `socket2` |
| `open64`, `openat`, `openat64` (reported as `open`) | `std::fs` |
| `pthread_create` | `std::thread::spawn` |
| `getaddrinfo` | `ToSocketAddrs` for host names |
| `nanosleep`, `clock_nanosleep` | `std::thread::sleep` |

By default, the first escape fails the run. The call returns `EPERM` (a sleep returns at once). compio-sim prints the call and a backtrace, and `Sim::block_on` returns `Error::Escape`:

```text
compio-sim: `open` ("/etc/hosts") reached the real machine from inside the simulation
   ...
  12: my_crate::config::load
             at ./src/config.rs:40:5
```

Fix it by using compio's API (`compio::fs`, `compio::net`, `compio::runtime::spawn_blocking`), which the simulation serves. If the call is really wanted, allow it or only warn:

```rust
let mut builder = compio_sim::Builder::new();
builder.escapes(compio_sim::Escapes::fail().allow("open")); // read a fixture
// or: builder.escapes(compio_sim::Escapes::warn());        // print once per call, let all through
```

These are not escapes:

- writes to stdout and stderr;
- the simulation driver's own placeholder fds;
- anything before or after a simulation runs on the thread;
- work inside `compio_sim::outside_simulation`.

Not yet caught: `read` and `write` on real fds, `stat`, `mkdir`, `unlink`, and file locks through `fcntl`.
