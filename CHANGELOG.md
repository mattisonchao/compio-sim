# Changelog

Each release that adds a feature is the next minor version; patch versions
only fix bugs. Releases before 0.3.0 are described in the GitHub Releases.

## 0.3.0

### Added

- Sockets built with `socket2` or `std::net` run on the simulated network
  (#1). While a simulation runs on the thread, libc's `socket`, `bind`,
  `listen` and `connect` are interposed: `socket` for an IPv4, IPv6 or Unix
  stream or datagram socket creates a simulated socket of the calling
  process, and `bind`, `listen` and `connect` on it go to the world, with the
  same address rules as compio's own ops. A listener built the usual way
  (`SO_REUSEADDR`, bind, listen) and adopted with `TcpListener::from_std`
  takes simulated clients. Socket options set through libc reach the world,
  so `SO_REUSEPORT` groups with a `SO_ATTACH_REUSEPORT_CBPF` program and
  `IPV6_V6ONLY` work for `socket2`-built sockets, UDP included.
- A blocking `connect` through libc (`std::net::TcpStream::connect`)
  connects to simulated servers (#1). It stops the simulation until the
  handshake ends, running only the world's events, and fails with
  `ETIMEDOUT` after Linux's 127 s of SYN retries, or the connect timeout if
  shorter.
- Linux bind-conflict semantics (#2): open TCP connections, accepted ones
  included, and connections in TIME_WAIT hold their port, so a `bind` over
  them fails with `AddrInUse` unless both sockets set `SO_REUSEADDR` (or both
  `SO_REUSEPORT`). `Builder::time_wait` sets how long TIME_WAIT lasts:
  60 virtual seconds by default, as Linux's `TCP_TIMEWAIT_LEN`, or `None` to
  turn it off.
- `Process::stop_core` stops one core of a running process while its other
  cores keep going: the core's tasks are dropped and the sockets it holds
  are closed. `Process::start_core` brings the core back empty, and
  `Process::is_core_stopped` tells whether it is stopped. Spawning on a
  stopped core with `process::try_spawn_on_core` fails with
  `SpawnError::Stopped`. The trace records `Event::CoreStop` and
  `Event::CoreStart` (#3).
- `runner::Config::from_env_with_prefix` reads the seed settings from
  `<PREFIX>_SEED`, `<PREFIX>_SEEDS`, `<PREFIX>_FIRST_SEED` and
  `<PREFIX>_CHECK_DETERMINISM`, and the replay hint of a failing seed names
  the same variables. `runner::Config::replay_hint` replaces that hint for
  projects that replay another way (#4).

### Changed

- Bind conflicts follow Linux (#2). A server that closes its listener and
  binds the same port again while connections on it are open, or during
  TIME_WAIT, now gets `AddrInUse` unless it sets `SO_REUSEADDR`. Restart
  tests that passed only because the simulator let the bind through need the
  option, or `Builder::time_wait(None)`.
- Sockets made with `socket2` or `std::net` inside a simulation are now
  simulated, instead of being escapes that fail the run (#1). `socket` for any
  other kind of socket (`AF_NETLINK`, `SOCK_RAW`, ...), `socketpair`, and
  `bind` or `connect` on a real socket still are escapes.
- compio-sim takes `compio-dst` =0.19.2-dst.2, which adds
  `compio::driver::sim::new_socket`, `bind_now` and `listen_now`.

### Tests

- Conformance cases, run on the kernel and on the simulator, for `socket`,
  `bind`, `listen` and `connect` through libc (#1) and for each
  bind-conflict rule (#2).
- Simulated tests for libc-built sockets, TIME_WAIT in virtual time, and
  stopping one core of a serving process.
