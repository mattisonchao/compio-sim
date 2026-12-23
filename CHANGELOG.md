# Changelog

Each release that adds a feature is the next minor version; patch versions
only fix bugs. Releases before 0.3.0 are described in the GitHub Releases.

## Unreleased

### Added

- Sparse files on the simulated disk: each file keeps the ranges written
  as extents, and a hole (a write past the end, or a `set_len` that grows
  the file) reads as zeros and takes no memory, so a write at 1 TiB holds
  only its own bytes. `Disk::usage` and the capacity count the bytes
  written, and `st_blocks` the 4096-byte blocks they take, as on ext4
  (a short symlink takes none); power loss and tearing work as before,
  and seeds replay unchanged unless a disk with a capacity holds files
  with holes (#85, #217).
- Barriers: `compio_sim_buggify::barrier("name").await` marks a point
  where a test can pause the code under test. `compio_sim::barrier::Barrier`
  registers one; `wait` hands the test each task that reaches it, in
  order, and the test resumes it, fails it with an error, or lets it go
  on after a delay. A task that stops waiting there (its process killed,
  its future dropped) is not handed out, and several tasks of the test
  may wait at one barrier at once. An unregistered barrier returns at
  once and draws nothing, so seeds replay unchanged (#92, #207, #208).
  `compio_sim_buggify::hook::Hook` gains a `barrier` method for them,
  with a default that registers none, so a hook of its own keeps
  working.
- `Sim::step(duration)` runs a simulation for a slice of virtual time,
  or until its clients finish, and reports whether they have, so a test
  can check the state between slices. A seed stepped to its end has the
  same trace as one `Sim::run` (#95).
- `net::hold` and `net::hold_oneway` queue every message between two
  groups of machines, TCP segments and UDP datagrams (and so QUIC), until
  `net::release` sends them in their original order with a fresh latency.
  `net::in_flight` lists the messages on their way or held between two
  groups (protocol, machines, addresses, length, send time), and
  `net::drop_held` loses one held datagram. `heal_all` releases holds too
  (#89). A SYN released after its connect timed out or was aborted
  connects nothing: its SYN-ACK is dropped (`connect attempt over` in
  the network log) and the server's side is reset, as for any late
  SYN-ACK (#188).
- Random TCP connection failures: `Builder::tcp_failure`,
  `net::set_tcp_failure` and `net::set_tcp_failure_between` take a
  `net::TcpFailure`, the rate at which a segment between machines breaks
  its connection (both ends fail with `ECONNRESET`, a connect with
  `ECONNREFUSED`) and the range a broken link's repair time is drawn from,
  while it refuses connects. The `ConnectionFailures` fault workload turns
  them on for the start phase. Off by default; seeds without them replay
  unchanged (#90).
- `COMPIO_SIM_NET_LOG=1` prints a readable log of the simulated network's
  messages to stderr: each send, hold, release, duplicate, drop (with its
  reason), delivery and read, with the virtual time, message id,
  protocol, length, machines and addresses. It only reads the network, so
  a run replays the same with it on or off (#93). The variable is read
  once, when the first simulation is built.
- Configurable network latency: `Builder::net_latency_distribution`
  draws each message's delay uniformly (the default) or with an exponential
  long tail (`net::LatencyDistribution`), and `net::set_latency` and
  `net::set_latency_between` take a `net::Latency` (bounds and
  distribution, or `Latency::fixed`) for every link or for the links
  between two groups. Defaults draw as before, so seeds replay unchanged
  (#91).
- Network stack settings: `Builder::ephemeral_ports` and
  `net::set_ephemeral_ports` set the range a machine picks ephemeral
  ports from (Linux's `32768..=60999` by default), so tests can run it
  out of ports; `Builder::tcp_buffers` and `Builder::udp_buffers` set the
  default send and receive buffer sizes of new sockets (Linux's 16384 and
  131072 for TCP, and 212992 each way for UDP); and
  `net::established` counts the established TCP connections of a group
  of machines. Defaults are unchanged, so seeds replay as before (#96).
- UDP multicast and broadcast on the simulated network: joining and
  leaving groups (`IP_ADD_MEMBERSHIP`, `IPV6_ADD_MEMBERSHIP` and their
  drops), `IP_MULTICAST_TTL`, `IPV6_MULTICAST_HOPS`, `IP_MULTICAST_LOOP`,
  `IPV6_MULTICAST_LOOP`, `IP_MULTICAST_ALL`, `IPV6_MULTICAST_ALL` and
  `SO_BROADCAST`, with Linux's defaults and errors (`EACCES` for a
  broadcast without `SO_BROADCAST`, `ENOBUFS` to join more than 20 IPv4
  groups; `IP_MULTICAST_ALL` is off on an IPv6 socket, so a dual-stack
  socket takes only the IPv4 groups it joins). Each datacenter is a
  subnet that a TTL of 1 and a broadcast stay in. Every copy goes through
  its own link's faults and shows in the network log.
  Programs that use neither replay as before (#94, #205, #206).

- With `--cfg compio_sim`, the divergence report names where each task it
  shows was spawned: the task that made the differing event, the task
  woken or polled, and the runnable ones. `compio::runtime::spawn`,
  `process::spawn_on_core` and `try_spawn_on_core` report their caller,
  and a process's main task the call that spawned the process
  (`process::spawn`, `spawn_on`, `process::Builder::spawn`, `Sim::host`,
  `Sim::client`), at every boot. Spawn sites are kept beside the trace:
  they never change the run, its digest or the replay comparison (#63).

### Changed

- The errors a simulation ends with say what to do next, on a second
  line: a deadlock what kind of wait to look for, a livelock which limit
  to raise (or that the loop must wait or yield), an escape how to let
  the call through, and a forced failpoint never reached that a site
  built against another `compio-sim-buggify` version is never seen. The
  first line is unchanged (#255).
- Before a run reports a deadlock, every simulated socket's fd is checked
  once, with `--cfg compio_sim`: a socket closed by a raw system call,
  which no libc hook sees, closes then, and its peer sees the close
  instead of the run failing with `Error::Deadlock`.
- compio-dst 0.19.2-dst.6. With `--cfg compio_sim`, a `spawn_blocking`
  closure no longer runs inline while the runtime's driver is borrowed:
  the driver queues it, and the runtime runs the queue on the simulation
  thread once it has released the driver, in the order the closures were
  reached. A closure may now submit operations (another `spawn_blocking`,
  for one) and spawn tasks; it used to panic with `BorrowMutError`. It
  still must not wait on anything the simulation produces, and must not
  cancel its own `spawn_blocking` task (#63). As on the thread pool, a
  closure runs once submitted although its task is dropped before it
  completes, and one whose process is killed first does not run
  (compio-dst 0.19.2-dst.7, #222). Replay: a seed whose code
  runs no blocking closure replays as with 0.4.x; one that does replays
  from its seed, but its trace can differ from the one 0.4.x recorded,
  since its closures now run after the driver poll rather than inside it.
  Also, a seed whose run depends on the iteration order of `std` hash maps
  can replay differently from 0.4.x: the simulated driver no longer makes
  maps from the thread's hash-map keys, so the maps the program makes get
  other keys. Such seeds still replay from their seed.
- A library's `buggify!` sites need `compio-sim-buggify` 0.5 when its
  tests run on compio-sim 0.5: a site built against 0.4 belongs to
  another crate, which the simulation never hooks, so it never fires,
  and a test that forces it fails with `Error::ForcedUnreached`. Move
  both to 0.5 together.
- Faster simulations, with every trace unchanged, so seeds replay as
  before: the simulated network, disk and scheduler find sockets, ports,
  ops and file bytes through indexes instead of scans. A seed the runner
  does not check for determinism keeps only the newest events of its
  trace (and the digest of all of them), so a long run under
  `#[compio_sim::test]` holds a few megabytes instead of hundreds; a
  checked seed, and a `Sim` built by hand, keep the whole trace (#244).
- A write or `set_len` at a huge offset no longer fails with `ENOSPC`
  for want of host memory, or against a disk's capacity for its hole:
  only the bytes written count, as on Linux (#85).
- Hash-map keys that an earlier simulation on the same thread made from
  its seed no longer fail the determinism check with
  `Error::StaleHashKeys`: they warn once per thread, since the
  simulations on the thread replay together. Keys the thread took from
  the OS before the simulation still fail it, as before (#37).
- Tooling: `just sim-test`, and so `just release-check`, runs each test's
  seeds in parallel, one per CPU, with the simulated I/O backend
  (`COMPIO_SIM_JOBS=0`; a `COMPIO_SIM_JOBS` already set wins). It builds
  with a new `sim` profile: optimized, with debug assertions and overflow
  checks. `just sim-replay` builds with the same profile, so a failing
  seed replays as it ran in the sweep. The sweep raises the soft limit
  on open files to the hard limit, since each simulated socket holds a
  real placeholder fd and many seeds at once can pass 1024.

### Fixed

- A keep-alive probe across a link that `net::hold` keeps goes
  unanswered, as across a partition, so keep-alive gives up on a peer
  behind a hold after its retries (`ETIMEDOUT`), established or in
  CLOSE_WAIT (#250); it was answered at once. A hold released before the
  last retry leaves the connection alive. Seeds that hold a link longer
  than a connection's keep-alive can replay differently.

### Tests

- `tests/placeholder_fstat.rs` pins #35: with 128 simulated sockets open, a
  long exchange that closes none makes no `fstat` call, and a close makes
  the next driver poll look at the placeholders. The binary counts the
  driver's `fstat` calls with hooks of its own.

## 0.4.14 (unreleased)

### Fixed

- A read with `MSG_OOB` fails with `ENOTCONN` on a TCP listener and with
  `EOPNOTSUPP` on a Unix datagram socket, as on Linux, instead of
  `EINVAL` and of ignoring the flag (#240).
- A real fd made inside a simulation and closed with a raw system call no
  longer makes I/O on another file that reuses its number an escape, in
  that run or a later one (#243).
- An RST after the peer's FIN no longer fails a TCP read with
  `ECONNRESET`: the read returns 0 and `SO_ERROR` reads `EPIPE`, as on
  Linux (#245).
- A simulated socket's fd closed by `fclose`, `freopen`, `close_range`,
  `closefrom`, or `syscall` with `SYS_close` or `SYS_close_range` closes
  the socket at once, as `close` does: the peer sees the close and the
  address is free, instead of the socket staying open until another close
  (#247). A close by a raw system call without libc is still seen only at
  the next close; the escapes skill describes it.
- A Unix socket is found through its file, as on Linux: connecting or
  sending through a renamed, hard-linked or symlinked socket file reaches
  the socket, and a file that is not a live socket's is refused (#248).
- An RST after a TCP socket's own shutdown for writing is reported by the
  next write (`ECONNRESET`), not the next read, as on Linux (#249).
- TCP keep-alive goes on probing after the peer's FIN, as on Linux, and
  gives up on a peer gone silent with `ETIMEDOUT` (#250).
- A failed seed's replay line, in a build with `--cfg compio_sim`, is
  followed by a reminder to keep the same `RUSTFLAGS`: the command alone
  rebuilt without the cfg and ran no simulated test (#254).
- A negative `SO_SNDBUF` or `SO_RCVBUF` request, such as -1, keeps the
  maximum buffer size, as on Linux, instead of the minimum (#258).
- An RST that answers data sent to a closed TCP socket travels the link
  from that socket's machine, behind the data and FIN it sent before it
  closed, instead of arriving first from the sender's own machine: the
  peer reads the reply and the end, then the reset, as on Linux (#268).
- A SYN-ACK that reaches a client which gave up its connect, and the RST
  that answers it, cross the link between the two machines, with its
  latency, clogs and partitions, instead of staying on the server's
  machine: the server's connection is reset after the round trip (#269).
- A TCP socket whose connection was reset, or that keep-alive gave up on,
  sends nothing when it is closed or its process is killed, as on Linux,
  instead of a FIN that its peer read as a clean end of the stream in
  place of its own reset (#271).
- A FIN that reaches a TCP socket after its connection was reset is
  dropped, as on Linux, instead of turning the reset's error into a clean
  end of the stream: a FIN in flight when `net::reset` hits, or held by a
  partition past a keep-alive timeout, no longer reads as `Ok(0)` (#272).

### Changed

- Seeds that read urgent data from a TCP listener or a Unix datagram
  socket can replay differently than in 0.4.13: the read fails as on
  Linux (#240).
- Seeds that read or write a file whose fd number a simulation used
  before, closed without libc, no longer fail with an escape (#243).
- Seeds whose TCP connection is reset after the peer's FIN can replay
  differently than in 0.4.13: reads see EOF where they failed with
  `ECONNRESET` (#245).
- Seeds that connect to a Unix path whose file is no live socket's are
  refused at connect, not on arrival, and can replay differently than in
  0.4.13 (#248).
- Seeds that write to a TCP socket shut down for writing after its peer
  reset it can replay differently than in 0.4.13 (#249).
- Seeds with keep-alive on a connection whose peer sent its FIN can
  replay differently than in 0.4.13: probes are sent and the connection
  can time out (#250).
- Seeds that set a socket buffer to a negative size can replay
  differently than in 0.4.13: the buffer is the largest, not the
  smallest (#258).
- Seeds where data reaches a TCP socket after it closed can replay
  differently than in 0.4.13: the RST that answers arrives later, after
  the closed socket's FIN, and crosses the link's faults (#268).
- Seeds where a client gives up a connect whose SYN reaches a listener
  can replay differently than in 0.4.13: the server's side is reset
  later (#269).
- Seeds that close a TCP socket after its connection was reset can
  replay differently than in 0.4.13: no FIN goes out (#271).
- Seeds where a FIN reaches a TCP socket after its connection was reset
  can replay differently than in 0.4.13: the read reports the reset
  (#272).

## 0.4.13 (2026-12-24)

### Fixed

- A disk write whose op is cancelled but lands anyway
  (`Disk::land_cancelled_at`, `DiskFaults::cancelled_write_lands`) fails
  with `ENOSPC`, without effect, when it would grow the files past the
  disk's capacity, as a write that runs does, instead of growing them past
  `Disk::set_capacity` (#200).
- A disk op still in flight when a `crash_at` cuts the power fails with
  `EIO` once the disk restarts (`Disk::restart`, `Disk::boot`), and is traced
  so, instead of running again on the restarted disk with its first trace
  entry left in flight (#202).
- A socket takes only the option levels it has, as on Linux: a Unix
  socket fails every level but `SOL_SOCKET` with `EOPNOTSUPP`, a UDP socket
  has no TCP level and a TCP socket no UDP level (`ENOPROTOOPT`, or
  `EOPNOTSUPP` to get one on an IPv4 socket), instead of keeping such
  options (#212).
- A TCP socket refuses the multicast TTL and interface with `EINVAL`, and
  the IPv6 multicast hop limit and interface with `ENOPROTOOPT`, as on
  Linux, instead of keeping them (#213).
- A TCP socket keeps its `IP_TOS` and `IPV6_TCLASS` without the two ECN
  bits, as on Linux, instead of as given (#214).
- `IP_PKTINFO`, `IP_RECVTOS`, `IPV6_RECVPKTINFO`, `IPV6_RECVTCLASS`,
  `IPV6_MULTICAST_IF` and `UDP_CORK` read 0 before they are set, as on
  Linux, instead of failing with `ENOPROTOOPT` (#215).
- `st_blocks` counts the whole 4096-byte blocks a file takes, in 512-byte
  units, as on ext4, and a short symlink takes none, instead of the size
  in 512-byte units (#219).
- A read of a TCP or UDP socket's error queue (`MSG_ERRQUEUE`) fails with
  `EAGAIN` at once, as on Linux, instead of waiting for data (a blocked
  escape through libc) or reading it (#226).
- A TCP read with `MSG_TRUNC` discards what it reads without copying it
  into the buffer, as on Linux (#227).
- A send with `MSG_OOB` on a datagram socket fails with `EOPNOTSUPP`, as
  on Linux, instead of ignoring the flag (#228).
- A read with `MSG_OOB` on a stream socket fails with `EINVAL`, as on Linux
  with no urgent data pending (the simulated network sends none), instead
  of reading ordinary data or waiting for it (#229).
- A seed whose code races a future against `compio::time::timeout` replays
  the same in a sweep as on its own: `timeout` (compio-dst 0.19.2-dst.5.1)
  polls its future before its deadline, instead of in an order that
  `select!` drew from a counter shared by the process, so which one won
  when both were ready depended on the seeds run before (#231). The docs
  and the determinism skill say to use `select_biased!` in place of
  `select!` under simulation.
- A disk op that `Disk::crash_at(.., CrashPoint::After, ..)` chose, and
  that is cancelled before it completes, loses power when it ends, whether
  its write landed or not, instead of never (#234).
- When a `fail_at` and a `crash_at(.., After)` choose the same disk op, it
  fails with the errno and then power is lost, instead of only failing
  (#235).
- A disk op still in flight when its machine powers off (`machine::kill`,
  `machine::reboot`) is cut by the power loss: it fails with `EIO`, and a
  write of it never lands, instead of landing in the page cache after the
  power was cut and reading back after the reboot (#236).

### Changed

- Seeds that cancel disk writes on a disk with a capacity, or restart a
  disk while ops are in flight on it, can replay differently than in
  0.4.12: a cancelled write that lands where it has no room now fails, and
  an op cut by a power loss no longer runs after the restart (#200, #202).
- Seeds whose code sets options on a socket that Linux refuses can replay
  differently than in 0.4.12: the calls fail as on Linux (#212, #213),
  a TCP socket reads its TOS and traffic class without the ECN bits
  (#214), and options never set read their defaults (#215).
- Seeds whose code reads `st_blocks` can replay differently than in
  0.4.12: it counts whole blocks (#219).
- Seeds whose code reads a socket's error queue can replay differently
  than in 0.4.12: the read fails at once (#226). So can seeds that read
  TCP with `MSG_TRUNC`, whose buffer now stays as it was (#227), or send
  urgent data on a datagram socket, or read it from a stream, which now
  fail (#228, #229).
- Seeds whose code uses `compio::time::timeout` can replay differently than
  in 0.4.12: when the result and the deadline are ready in the same poll,
  `timeout` now always returns the result (#231).
- Seeds that cancel a disk op chosen by a `crash_at` after it can replay
  differently than in 0.4.12: power is lost then (#234).
- Seeds that fail and crash after the same disk op can replay differently
  than in 0.4.12: power is lost after the failure (#235).
- Seeds that power a machine off while a write is in flight on its disk,
  with `land_cancelled_at` or `cancelled_write_lands` set, can replay
  differently than in 0.4.12: the write no longer lands (#236).
- compio-sim depends on compio-dst 0.19.2-dst.5.1 (was 0.19.2-dst.5), whose
  `timeout` polls its future before its deadline (#231). Code built with
  compio-sim takes the same version.

## 0.4.12 (2026-12-23)

### Fixed

- On a simulated socket or file, libc's `fcntl(F_GETFL)` reports what Linux
  does (a socket is read-write; a file has its access mode and the status
  flags it was opened with, which `F_SETFL` changes for every fd of it,
  `O_APPEND` taking effect on writes), and `posix_fadvise` and `flock` on a
  socket succeed, instead of answering as the placeholder pipe behind the
  fd (#192).
- A TCP read of zero bytes that may wait returns 0 at once, as on Linux,
  instead of waiting for data; one that may not still fails with `EAGAIN`
  (#193).

### Changed

- Seeds whose code reads a simulated fd's status flags or changes a
  file's, or reads zero bytes from a TCP socket can replay differently
  than in 0.4.11: the calls return as on Linux (#192, #193).

## 0.4.11 (2026-12-22)

### Fixed

- A receive that waits on a datagram socket, UDP or Unix, ends with 0
  bytes when its socket shuts down reading, as on Linux, instead of
  waiting forever; one that may not wait still finds nothing (#184).
- An accept that waits on a Unix listener fails with `EINVAL` when the
  listener shuts down reading, as on Linux, instead of waiting forever; a
  non-blocking one still fails with `EAGAIN` (#185).
- A late SYN-ACK of an earlier connect attempt of a socket (one that timed
  out or was aborted) no longer completes the socket's next connect: as on
  Linux, it matches nothing and the server's side of it is reset (#188).
- A shutdown of a TCP socket whose connect is still waiting for the
  handshake succeeds and aborts the connect with `ECONNRESET`, as on
  Linux, instead of failing with `ENOTCONN` (#186).

### Changed

- Seeds whose code shuts down a datagram socket or a Unix listener while a
  call waits on it, or shuts down a socket whose TCP connect is still
  waiting, or connects a socket again after a connect that timed out can
  replay differently than in 0.4.10: the calls end as on Linux (#184,
  #185, #186, #188).

## 0.4.10 (2026-12-22)

### Fixed

- A TCP socket whose SYN meets a socket that is connecting back to it
  opens the connection with it, as Linux's simultaneous open does: a
  socket that connects to its own address is connected to itself, and two
  sockets that connect to each other at once are connected, instead of
  being refused (#150).
- A TCP connection closed both ways is over, as on Linux, though the
  program still holds its socket: `getpeername` and `shutdown` fail with
  `ENOTCONN`, `TCP_INFO` reports `TCP_CLOSE`, and a port the system
  picked is given back, while the side that closed first holds its
  address in TIME_WAIT; closing the socket later sends nothing and starts
  no TIME_WAIT (#176).
- A shutdown of a TCP socket that never connected, which fails with
  `ENOTCONN`, is kept for the connection the socket makes later, as on
  Linux: shut for writing, its sends fail with `EPIPE` and no FIN is sent;
  shut for reading, it reads the end of the stream; it can't connect to
  itself (`ECONNABORTED`). A failed connect forgets it (#177).
- A bind that fails because the port is taken resets the address a
  socket still reports after a refused connect to the wildcard, keeping
  the port, as on Linux (#178).
- Unix sockets follow Linux's af_unix where it differs from IP: a
  datagram socket finds its peer, a socket, when it connects or sends
  (`ECONNREFUSED`, `ENOENT`, `EPERM`), and leaving it drops what was
  received; connecting and sending bind no name; a peer is named as it
  is when asked; and errors and shutdowns are af_unix's (#182).
- A stream write waiting for room on full buffers fails with `EPIPE` when
  its socket shuts down writing, as on Linux, instead of waiting forever
  (#183).

### Changed

- Seeds whose code connects a TCP socket to itself or two sockets to each
  other at once, keeps a socket whose connection closed both ways, shuts
  down a TCP socket before it connects, or binds again after a refused
  connect can replay differently than in 0.4.9: these sockets now
  connect, close, and keep their names as on Linux (#150, #176, #177,
  #178).
- Seeds that use Unix sockets can replay differently than in 0.4.9:
  their calls now succeed and fail, and name their peers, as on Linux
  (#182).

## 0.4.9 (2026-12-22)

### Fixed

- `shutdown` on a Unix socket succeeds in any state, as on Linux, instead
  of failing with `ENOTCONN` when it never connected; a Unix datagram
  socket shut down for writing fails later sends with `EPIPE` (#163).
- Opening with `O_CREAT | O_DIRECTORY` fails with `EINVAL`, `O_TRUNC`
  empties a file opened only for reading, and `O_TRUNC` on a directory
  fails with `EISDIR`, as on Linux (#167).
- An empty positional write past the end of a file writes nothing, as on
  Linux: the file no longer grows to the offset, and a full disk no longer
  fails it with `ENOSPC` (#168).
- A directory's permission bits are enforced, as on Linux for a user
  that isn't root: looking up an entry needs its search permission,
  adding or removing one needs write permission, listing it needs read
  permission, and moving a directory to another parent needs write
  permission on it (`EACCES`) (#172).

### Changed

- Seeds whose code shuts down a Unix socket that never connected, sends
  on a Unix datagram socket after shutting it down for writing, opens with
  `O_TRUNC` for reading only or with `O_CREAT | O_DIRECTORY`, or writes
  nothing past the end of a file can replay differently than in 0.4.8:
  the calls now succeed or fail, and files keep their size, as on Linux
  (#163, #167, #168).
- Seeds whose code takes permissions away from a directory can replay
  differently than in 0.4.8: calls that went through now fail with
  `EACCES`, as on Linux (#172).

## 0.4.8 (2026-12-22)

### Fixed

- A UDP send binds the socket's port before it looks at the destination,
  so one that fails leaves the socket bound, and a `sendto` to port 0
  fails with `EINVAL`, as on Linux (#152).
- Dissolving a UDP association (a connect to `AF_UNSPEC`) gives back a
  port the system picked and an address a route chose, as on Linux; an
  address or a port the program bound stays (#153).
- Shutting down a UDP socket for writing makes later sends fail with
  `EPIPE`, as on Linux, even when the shutdown itself fails with
  `ENOTCONN` (#154).
- A UDP `sendto` the unspecified address goes to this host over loopback,
  as a connect does (#155).
- A UDP send reports, and clears, an ICMP refusal an earlier datagram drew
  (`ECONNREFUSED`), as on Linux (#156).
- A UDP socket connected to port 0 takes datagrams from any port of its
  peer, and a datagram that only sockets connected to another peer could
  take draws a port unreachable (`ECONNREFUSED` for a connected sender),
  as on Linux (#157).
- A connection broken by `net::reset` gives back a port the system picked
  and an address a route chose, as one broken by an RST that arrives does;
  ports the program chose stay bound (#159).

### Changed

- Seeds whose code sends UDP datagrams after a failed send, a disconnect
  or a shutdown, sends to `0.0.0.0` or `::`, or sends to a socket
  connected to another peer, or that call `net::reset`, can replay
  differently than in 0.4.7: their sockets now bind, fail, deliver and
  give back ports as on Linux (#152-#157, #159).

## 0.4.7 (2026-12-22)

### Fixed

- A connect to the unspecified address goes to loopback, a TCP socket
  bound to the wildcard connects from the route's address (as the server
  sees it), and a UDP socket connected to port 0 has no peer, as on Linux
  (#146).
- A refused, timed-out or reset TCP connection gives back a port the
  system picked and an address a route chose, as on Linux, though
  `getsockname` still reports them; a reset connection fails `getpeername`
  and `shutdown` with `ENOTCONN`; a shut-down listener keeps a port the
  program chose (#147).
- `bind` and `connect` check an address's family and length, an IPv6
  socket's reach to IPv4 and back, and a stream's state before the
  address, in Linux's order; a failed UDP connect leaves the port bound,
  and IPv6 options on an IPv4 socket fail (#148).

### Changed

- Seeds whose code connects to `0.0.0.0` or `::`, connects a TCP socket
  bound to the wildcard, or binds again after a failed connect can replay
  differently than in 0.4.6: their sockets now get the addresses and ports
  Linux gives them (#146, #147).

## 0.4.6 (2026-12-21)

### Changed

- Uses compio-dst 0.19.2-dst.5: executor use-after-free on drop during a
  remote wake, and an io_uring accepted-socket fd leak on runtime drop,
  are fixed upstream of the simulator; no API change.

### Fixed

- A path whose last component is `.` or `..` is no longer taken as the
  directory before it: rename fails with `EBUSY`, rmdir of `.` with
  `EINVAL`, and a last `.` needs an existing directory before it, as on
  Linux (#139).
- `link` checks that its source exists before it looks at the
  destination, so a missing source fails with `ENOENT` (#140).
- A rename over a directory that holds the source fails with `ENOTEMPTY`,
  as on Linux, instead of `EISDIR` or `ENOTDIR` (#141).

## 0.4.5 (2026-12-21)

### Fixed

- `socket` takes only the protocols Linux has for the socket's type and
  fails any other with `EPROTONOSUPPORT`, instead of keeping it (#132).
- `getsockopt` answers options never set as Linux does, among them
  `SO_RCVTIMEO`, `SO_SNDTIMEO` and `SO_ACCEPTCONN`, instead of failing
  with `ENOPROTOOPT`; so do `read_timeout()` and `is_listener()` (#133).
- `check_kv` no longer reports a violation for a linearizable history in
  which an open write is seen only through an open compare-and-set that
  expects its value; it kept the compare-and-set but left the write out
  (#136).

## 0.4.4 (2026-12-21)

### Fixed

- `bind` of a Unix socket that names only the family autobinds an
  abstract name of five hex digits, as on Linux, instead of leaving the
  socket unnamed (#119).
- `listen` on a Unix stream socket that was never bound fails with
  `EINVAL` instead of making a listener nobody can reach (#120).
- `connect` on a listening TCP socket fails with `EISCONN`, not `EINVAL`
  (#121).
- `accept` on a datagram socket fails with `EOPNOTSUPP`, not `EINVAL`
  (#122).
- A path that goes up with `..` after a symlink goes up from where the
  link points, and `..` after a regular file fails with `ENOTDIR`, as on
  Linux; the simulation resolved `..` before the symlinks and could open
  a different file (#126).
- `Disk::latent_error` takes a range past the largest offset instead of
  panicking on overflow (#127).

### Changed

- Paths that use `..` after a symlink now resolve as on Linux, so a seed
  that opened such a path can open a different file, and replay
  differently, than on 0.4.3 (#126).

## 0.4.3 (2026-12-21)

### Fixed

- A UDP datagram larger than one IP packet carries (65507 bytes over IPv4,
  65527 over IPv6) fails with `EMSGSIZE` instead of being sent (#98).
- libc `sendmsg` reads a `msg_namelen` of 0 as no destination and clamps a
  longer one than a `sockaddr_storage`, and a datagram destination too
  short for its family fails with `EINVAL`, as on Linux (#99).
- libc `readv` and `writev` on a simulated socket fail with `EINVAL` for a
  negative count or one past 1024, instead of reading it as 0 (#100).
- A send with a destination on a Unix stream fails with `EISCONN` (or
  `EOPNOTSUPP` when not connected) instead of ignoring it (#101).
- `setsockopt` checks and normalizes values as Linux does: switches read
  back as 0 or 1, a socket, TCP or IPv6 option shorter than an int fails
  with `EINVAL`, `IP_TTL` takes 1 to 255 or -1 for the default, and
  `SO_LINGER` keeps `l_onoff` as 0 or 1 (#102).
- UDP and Unix sockets start with Linux's default buffer sizes, 212992
  bytes each way, instead of TCP's 16384 and 131072. Unix streams size
  their flow control from these, so they hold more in flight (#108).
- `shutdown(SHUT_RD)` on a TCP listener frees its address for another
  socket, as on Linux, instead of keeping it bound (#109).
- `Disk::boot` leaves out image entries under a missing directory, as
  `Disk::snapshot` does, instead of keeping them where a new directory of
  that name would show them (#110).
- `shutdown(SHUT_RD)` on a Unix listener keeps the connections already
  queued, which can still be accepted, and refuses new ones, as on Linux,
  instead of resetting the queue and failing `accept` with `EINVAL` (#117).

### Changed

- Seeds that make large Unix-stream writes can replay differently than in
  0.4.2: the larger default buffers let more bytes be in flight (#108).
- Tooling: `just sim-test`, and so `just release-check`, runs each test's
  seeds in parallel, one per CPU, with the simulated I/O backend
  (`COMPIO_SIM_JOBS=0`; a `COMPIO_SIM_JOBS` already set wins). It builds
  with a new `sim` profile: optimized, with debug assertions and overflow
  checks. `just sim-replay` builds with the same profile, so a failing
  seed replays as it ran in the sweep. The sweep raises the soft limit
  on open files to the hard limit, since each simulated socket holds a
  real placeholder fd and many seeds at once can pass 1024.

## 0.4.2 (2026-12-21)

0.4.1 was not published; its fixes ship in 0.4.2 and are listed below with
the new ones.

### Fixed

- Inode numbers no longer depend on the host's `TMPDIR`. The directories
  on the way to the host's temporary directory take numbers of their own,
  so a seed replays the same on every host (#64).
- `COMPIO_SIM_SEEDS=0` fails the sweep instead of passing with no seed run;
  `COMPIO_SIM_SEED=18446744073709551615` (and a sweep that reaches
  `u64::MAX`) runs that seed; a seed variable set to nothing counts as
  unset instead of panicking (#65).
- A `MachineBoot` callback that restarts a process no longer makes the
  reboot boot it a second time (#66).
- Quiescence puts back the disk faults and capacity each disk had when
  setup ended, instead of clearing faults and limits a workload set in
  `setup` (#67).
- A stuck check phase names the fault workloads whose checks did not
  finish; it used to print `checks of []` (#68).
- `DiskFailures::capacity_margin(u64::MAX)` no longer overflows (#69).
- On x86_64, aws-lc mixes the `RDRAND` instruction into its draws, which
  no simulation can seed. The start-up self-test warns when a binary links
  aws-lc on a CPU with `RDRAND`, and the determinism guide says to use ring
  for crypto in simulations (#83).
- A TCP connect shares an ephemeral port with connections to other peers,
  ports in TIME_WAIT included, as Linux does; out of ports it fails with
  `EADDRNOTAVAIL` (#71).
- A control message needs room for its length (`CMSG_LEN`), not its
  padding; one that doesn't fit is cut and sets `MSG_CTRUNC` (#72).
- `getsockopt(SO_ERROR)` clears the error it reads, and reports a stream's
  failed connect or reset (#73).
- Connect and send check the address family: `EAFNOSUPPORT` for an IPv6
  address on an IPv4 socket, `ENETUNREACH` for an IPv4-mapped address on an
  IPv6-only socket; UDP `connect(AF_UNSPEC)` removes the peer (#74).
- A libc `connect` on a non-blocking socket returns `EINPROGRESS` and
  reports through `SO_ERROR`, instead of blocking (#75).
- `shutdown` succeeds on a listener (shutting the read side stops it
  listening) and on a connected UDP socket (#76).
- `recv` honours `MSG_TRUNC` (a datagram's full length) and `MSG_WAITALL`
  (fill the buffer) (#77).
- With `SO_REUSEPORT` on all of them, sockets may bind a wildcard and a
  specific address on the same port (#78).
- A write cancelled after a `crash_at` power loss no longer lands on the
  restarted disk (#70).
- `O_CREAT|O_EXCL` through a dangling symlink fails with `EEXIST` instead
  of creating the target (#79).
- `O_CREAT` on an existing directory fails with `EISDIR` whatever the
  access mode (#80).
- Writes and `set_len` at offsets past `i64::MAX` fail with `EINVAL`
  instead of panicking, and a file size the host can't allocate fails with
  `ENOSPC` instead of aborting (#81).
- Writes to files opened with `O_DSYNC` or `O_SYNC` are durable when they
  return (#84).
- Several operations waiting on one socket (accepts, reads, writes,
  receives) all complete; the earlier one no longer hangs (#38).
- libc `read`, `write`, `send` and `recv` on a socket with `O_NONBLOCK`
  fail with `EAGAIN` instead of reporting an escape (#39).
- `listen` on a connected socket fails with `EINVAL` and leaves the
  connection alone (#40).
- The first read or write after a reset of an established connection fails
  with `ECONNRESET`; later writes fail with `EPIPE` (#41).
- Unix sockets bind and connect to abstract names (#42).
- A UDP socket bound to a wildcard address reports the route's source
  address once connected (#43).
- A cross-directory rename no longer lets a later change to the same name
  become durable first, so a reused name stays put and an unlinked file
  does not come back (#44).
- A change under a directory that is later renamed becomes durable when the
  renamed directory is synced (#45).
- With `RenameOrdering::Lenient`, a rename made durable by a directory sync
  keeps the whole file across a power loss (#46).
- Deleted files free their inodes and space; an unlinked, closed file no
  longer counts against the disk's capacity (#47).
- Renaming a file onto another hard link of itself does nothing, as on
  Linux (#48).
- `Disk::restart()` closes its open files and releases their locks (#49).
- Truncating a file clears latent read errors past the new end (#50).
- `fdatasync` makes a shrink durable, as on Linux (#57).
- `dup2`/`dup3` onto a simulated socket's last fd frees its address with
  compio-dst 0.19.2-dst.4, whose driver no longer maps a reused fd number
  to the replaced socket.
- `just sim-test` and `just sim-replay` build with `--cfg compio_sim` on
  Linux. The CI seed sweep, `release-check` and the nightly sweep ran none
  of the simulated-I/O tests before (#62).
- Docs: under `--cfg compio_sim`, a `spawn_blocking` closure runs inline on
  the simulation thread and must not wait on anything the simulation
  produces (#60).
- A panic in a task nobody awaits now fails the run: a task that was
  detached, or whose `JoinHandle` was dropped unread, in a process or in the
  test body. Its panic used to be printed and then lost, so the seed passed.
  A panic the program awaits and handles still does not fail the run (#52).
- A panic in a process's main task is no longer lost when the same poll
  woke the test body and the body then finished (#51).
- A `TestSpec` with no workloads now runs its start phase, and so its fault
  workloads, for the whole duration. The phase used to end as soon as it
  began, and no fault ever fired (#53).
- A spec function or `Config::configure` closure that makes a `HashMap` no
  longer fails every seed with `Error::StaleHashKeys`. The runner now makes
  each seed's hash-map keys from the seed before the test configures its
  builder (#54).
- `linearizability::check_kv` no longer reports a violation when a failed
  compare-and-set is explained by a write whose outcome is unknown (#55).
- `#[compio_sim::test]` no longer hides a helper named `spec` or `body` in
  the test's module. A spec test that called its own `spec()` used to recurse
  until its stack overflowed (#56).
- Docs: clock skews from `ClockSkew` stay through quiescence into the check
  phase; the fault workloads' module doc said every fault is undone.

### Changed

- Seeds replay differently on hosts whose `TMPDIR` is deeper than `/tmp`,
  as their inode numbers no longer shift with it (#64). With `TMPDIR=/tmp`
  nothing changes.
- A TCP connect may pick a different ephemeral port once ports wrap or
  meet one in TIME_WAIT (#71).
- A stream `recv` with `MSG_WAITALL` no longer draws a read size, so code
  that passes it replays differently (#77).
- Dependencies: compio-sim takes `compio-dst` =0.19.2-dst.4, whose executor
  reports panics that nobody reads (#52).
- Seeds of a `TestSpec` with no workloads replay differently, as their start
  phase now lasts its duration (#53).
- Seeds that lose power after unlinking files draw differently, as a power
  loss draws a fate only for inodes still in use (#47). Seeds that hit the
  fixed directory-sync and lenient-rename paths keep different durable
  outcomes (#44, #46).
- Seeds that rebind a NAT in front of a connected, wildcard-bound UDP client
  draw differently (#43).

### Tests

- Repros for each fix: conformance pins in `socket_waiters.rs` and
  `fs_links.rs`, which pass on Linux with io_uring and polling, and sim tests
  in `disk_namespace.rs`, `reported_failures.rs` and `attribute_helpers.rs`.
- Pins changed to Linux's behaviour: `tests/disk.rs`
  `sync_data_makes_a_shrink_durable_and_keeps_metadata_pending` (#57) and
  `tests/world.rs`
  `a_writer_blocked_on_full_buffers_fails_when_the_peer_closes`, which now
  expects `ECONNRESET` (#41).

## 0.4.0

### Added

- `runner::Config` shows the seeds it will run and whether it checks
  determinism as the public fields `seeds`, `check_determinism` and
  `check_determinism_seeds`, so code that reads the configuration from the
  environment sees what it selected (#20, #26).
- `Config::check_determinism_seeds(n)` and
  `COMPIO_SIM_CHECK_DETERMINISM_SEEDS=<n>` limit the determinism check to the
  first `n` seeds of a sweep and run the rest once. A single-seed replay is
  always checked (#26).
- `Config::run_once(name, body)` runs a body once under the first configured
  seed and returns its value, with the same seed variables and replay line
  as a sweep (#20).
- `Config::configure(f)` sets `Builder` defaults for every test of a
  configuration. They apply before a test's own `Test::configure`, so the
  test's settings win (#21).
- `Config::run` and `Config::run_test` return a `runner::Sweep` with the
  seeds that ran and the coverage report they added up to (#25).
- `Config::report_dir(dir)` and `COMPIO_SIM_REPORT=<dir>` append one JSON line
  per passing sweep (test name, seeds, `sometimes!`/`always!` counts and
  `buggify!` failpoints reached and fired) to `<dir>/<test binary>.jsonl`,
  for CI summaries (#25).
- `Builder::build` detects `std` hash-map keys (`RandomState`) that the thread
  made before the simulation, which make maps iterate in an order the seed
  does not decide. It warns once per thread; under the new
  `Builder::check_determinism`, which the runner sets for the seeds it
  checks, the run fails with `Error::StaleHashKeys`, naming the cause (#32).
- `compio_sim::on_fresh_thread(f)` runs a closure on a fresh thread, as the
  runner runs each seed, for harnesses that build simulations themselves. The
  crate docs gain a section, "Hash maps and determinism" (#32).
- Under `Builder::check_determinism`, the trace records each task wake and
  poll (`Event::Wake`, `Event::Poll`) with the Random and PCT schedulers, so
  two runs that wake tasks in another order fail the determinism check at the
  first differing wake rather than at the end of the trace. Without the check
  nothing more is recorded (#19).
- `Trace::divergence_report` and the runner's determinism failure now explain
  the split: both runs' events at the first difference with the task that
  made each and the call site of `compio_sim::rand` draws, the runnable tasks
  at a differing wake or poll, and a few events before and after (#19).
- `Config::warm_up(true)` and `COMPIO_SIM_WARM_UP=1` run the first seed once,
  discarded, before the sweep, so process-wide state made lazily on first use
  no longer fails the determinism check of whichever test runs first (#19).
- `buggify!(name = .., off)`: a site that is off unless a test forces it and
  never draws from the seed, so adding one leaves every seed's trace as it
  was. `buggify!(name = .., off, fired = expr)` lets the caller decide when it
  fires, and the coverage report counts it. `buggify::unforce` and
  `Builder::buggify_unforce` undo a force (#23).
- Names for machines and processes: `Machine::name`, `Process::name`,
  `machine::by_name` and `process::by_name`. An empty name becomes
  `machine-<number>` or `process-<number>`. The trace keeps the names
  (`Trace::machine_name`, `Trace::process_name`, `Trace::describe`, and a
  `Display` with one event a line), and the report of a seed that does not
  replay names the processes its differing events are about (#22).
- `getsockopt(IPPROTO_TCP, TCP_INFO)` on simulated TCP sockets: a Linux
  `struct tcp_info` with the connection's state, byte and segment counters,
  a smoothed round-trip time from the simulated path latency, and its
  delivery rate. A listener reports `LISTEN`; UDP and Unix sockets fail with
  `EOPNOTSUPP`, as on Linux. Conformance cases pin the shared behaviour (#34).
- libc `accept` and `accept4` on a simulated listener are served, as `recv`
  is: a queued connection comes back at once with a new fd and the peer's
  address, a connection still on the network is waited for (the world
  delivers its own events), and a listener with `O_NONBLOCK` fails with
  `EAGAIN`. A std `TcpListener` built in a simulation now accepts; it was an
  escape. `accept4` sets the new fd's `SOCK_NONBLOCK` and `SOCK_CLOEXEC`
  (#27).

### Changed

- A `buggify!` site with `p = 0` no longer draws from the seed or records an
  enablement in the trace, so seeds that reach one may run differently from
  0.3 (#23).
- compio-sim takes `compio-dst` =0.19.2-dst.3, whose driver looks for closed
  placeholder fds only after the interposed `close` reports one, instead of
  checking every placeholder with `fstat` on every poll (7 to 15% of run time,
  more with hundreds of sockets). Runs replay as before (#35).
- libc `socket()` placeholders now take `O_NONBLOCK`/`FD_CLOEXEC` from
  `SOCK_NONBLOCK`/`SOCK_CLOEXEC`, as Linux does, so std's `set_nonblocking`
  and `fcntl` reach the flag that `accept` reads (#27).

### Fixed

- `dup`, `dup2`, `dup3` and `fcntl(F_DUPFD/F_DUPFD_CLOEXEC)` of a simulated
  socket's fd, and so std's `try_clone`, make another fd of the same
  simulated socket. They used to copy only the placeholder pipe, so options
  set and I/O done through the copy (an `SO_ATTACH_REUSEPORT_CBPF` program,
  say) failed with `ENOTSOCK` or never reached the socket. Closing one fd
  leaves the others working; the socket closes, and frees its address, with
  its last fd. `dup2` or `dup3` onto a simulated socket's fd closes that
  socket first, as close(2) does (#33).

### Tests

- Conformance cases on io_uring, polling and the simulator for `dup`,
  `dup2`, `dup3` and `F_DUPFD` of a socket's fd (#33), `TCP_INFO` (#34),
  std `accept` on a listener made through libc (#27), and binding the
  IPv4-mapped loopback on IPv6 sockets through every way of making one,
  with `IPV6_V6ONLY` off, unset or on (#17).
- Hash-map keys made before a simulation: the warning, `Error::StaleHashKeys`
  under the determinism check, and `on_fresh_thread` (#32).
- Determinism: two runs that wake tasks in another order fail at the first
  differing wake, the divergence report names the tasks and call sites, and
  `warm_up` keeps lazily made process-wide state out of the first test's
  check (#19).
- `buggify!` sites that are off until forced draw nothing from the seed, and
  `unforce` undoes a force (#23).
- Names of machines and processes in the trace and in a seed's replay report
  (#22).
- Runner unit tests for the sweep: the seeds read back from each form, the
  determinism sample, `run_once`, `configure` defaults, the returned `Sweep`
  and the `report_dir` JSON lines (#20, #21, #25, #26).
- Reaping only after a reported close (#35) runs under the existing reap and
  close-release tests, now against compio-dst 0.19.2-dst.3.

## 0.3.2

### Fixed

- Stopping a server whose accept was in flight now frees its address before
  another task runs, as close(2) does. A cancelled op kept its fd until its
  driver next polled, and the run loop polled drivers only once no task was
  ready, so a synchronous bind right after the stop failed with AddrInUse.
  The run loop now polls the driver right after a tick that cancelled an op,
  as compio's own `block_on` polls after each tick (#28).
- The interposed `close` no longer panics (caught, but printed by the panic
  hook) when the simulation driver closes its own fds while it reaps dropped
  sockets or reuses an fd number (#30, #31).

### Changed

- Runs that cancel an op may interleave differently from 0.3.1, since the
  driver is now polled right after the tick that cancelled it (#28). Runs
  without a cancel replay as before.

### Tests

- Stopping an adopted listener's server with an accept in flight and
  binding its address again at once, 100 times with no time passing (#28).
- Reaping dropped sockets and reusing fd numbers never panics in the close
  hook (#30, #31).

## 0.3.1

### Fixed

- Closing a simulated socket's fd now releases its address at once, as
  close(2) does, so a synchronous bind right after dropping a listener no
  longer fails with AddrInUse (#24).

### Tests

- Two core-local tests that counted dropped values in one shared counter
  could fail now and then when the test harness ran them at the same time;
  each now counts its own drops (#12).

## 0.3.0

### Fixed

- A real io_uring inside a simulation is now an escape (#5). The
  `io-uring` crate, which a compio that is not the simulated one drives,
  calls `syscall(SYS_io_uring_setup)` and `io_uring_enter` by number, going
  around the libc wrappers that escape detection watched. libc's `syscall`
  is now interposed: `io_uring_setup` inside a simulation is an escape, and
  so are `io_uring_enter` and `io_uring_register` on a ring made inside.
  `SYS_getrandom` still gets seeded bytes, and every other number goes to
  libc unchanged.
- TIME_WAIT starts when the peer's FIN arrives, not at close (#9). The side
  that closes first holds its address in FIN_WAIT until the peer's FIN, at
  most 60 s as Linux's `tcp_fin_timeout` for an orphan, and then for the
  TIME_WAIT duration. A RST frees the port in either state, and so does data
  that reaches the closed side in FIN_WAIT. Packets to a closed socket that
  still holds its address respect partitions.
- `SO_LINGER` with a zero timeout aborts the connection (#7). It was stored
  but ignored: now close sends a RST, the peer's next read fails with
  `ConnectionReset`, and no TIME_WAIT is left. A value shorter than
  `struct linger` fails with `EINVAL`, as on Linux.
- Binding an IPv4-mapped address (`::ffff:a.b.c.d`) on an IPv6-only socket
  fails with `EINVAL`, as on Linux, instead of succeeding (#8). A dual-stack
  socket still binds it.
- libc I/O on a socket made through libc no longer acts on its placeholder
  fd (#6). `send`, `recv` and their `to`, `from` and `msg` forms, `read`,
  `write`, `readv`, `writev` and `shutdown` on a simulated socket go to the
  world. A blocking call waits while the packets it needs are on the
  network; if it would wait for another task, which cannot run while the
  thread blocks, it is an escape that says to hand the socket to compio with
  `from_std` (with `MSG_DONTWAIT`, `EAGAIN`). `accept`, `accept4`,
  `sendmmsg` and `recvmmsg` on a simulated socket are always escapes.
- The run loop no longer builds its list of runtimes again at every step,
  which took 7% of the time of a long network test; it rebuilds the list
  only after a process boots for the first time (#10).
- A busy-wait on the clock inside one poll now ends (#16). It used to hang:
  virtual time stood still within a scheduler step. Past 100,000 clock reads
  in one step, each read moves virtual time by 100 ns, so a loop waiting for
  a moment passes it, and at 10,000,000 reads (about a second of virtual
  time spinning) the run fails with `Error::Livelock`.
  `Builder::clock_spin` takes a `time::ClockSpin` with the threshold, step
  and limit, or `None` to keep the clock still within a step.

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
  `<PREFIX>_SEED`, `<PREFIX>_SEEDS`, `<PREFIX>_FIRST_SEED`,
  `<PREFIX>_CHECK_DETERMINISM` and `<PREFIX>_COVERAGE`, and the replay hint of a failing seed names
  the same variables. `runner::Config::replay_hint` replaces that hint for
  projects that replay another way (#4).
- Lenient rename ordering (#13). `Disk::set_rename_ordering` with
  `fs::RenameOrdering::Lenient` orders a rename that replaces an existing
  file after the moved file's earlier writes, as ext4 does with its default
  `data=ordered` and `auto_da_alloc` options: after a power loss that keeps
  the rename, the name holds the whole new content. `RenameOrdering::Strict`,
  all that POSIX promises, stays the default, with the same outcomes per
  seed as before; `Disk::rename_ordering` reads the setting.
- `core_local!` and `CoreLocal`, in `compio-sim-buggify` and re-exported by
  compio-sim (#12): thread-locals with one value per simulated core. With
  `--cfg compio_sim`, each core of each process incarnation has its own
  value, made on first use and dropped when the process is killed or the
  core stopped, so a per-thread registry is no longer shared by every core
  and machine of a simulation. Outside a simulation, and without the cfg,
  each static is the `thread_local!` it declares.
- `Builder::cancelled_accept_lands(p)`, a fault for the race on io_uring
  where an accept completes in the kernel just as it is cancelled and the
  driver closes the connection it took (#11): when an accept that waits on a
  listener is cancelled while a connection is queued, the head of the queue
  is taken and closed with probability `p`, so its client sees the
  connection close. `net::set_cancelled_accept_lands` changes it at run time
  until `net::heal_all`. Off by default; existing seeds replay unchanged.
- `runner::Config::jobs`, and `COMPIO_SIM_JOBS` (`<PREFIX>_JOBS` with
  `from_env_with_prefix`), run up to that many seeds of a test at once, each
  on a thread of its own; 0 means one per CPU (#10). The seeds running at
  once are counted across the process, and a sweep still reports the lowest
  failing seed. The default stays 1, since seeds of one test may share real
  files or ports under a fixed name.

### Changed

- `Error::Livelock` gains a `cause` field, a `LivelockCause` (`Steps` or
  `ClockSpin`, non-exhaustive), saying which kind of livelock ended the run
  (#16). Code that matches every field of the variant must name it, or use
  `..`.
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
- Simulated tests for libc-built sockets, TIME_WAIT in virtual time,
  stopping one core of a serving process, lenient renames across power
  loss, io_uring escapes, core-local values, the cancelled-accept fault,
  running seeds in parallel and busy-waiting on the clock.
- Conformance cases on io_uring, polling and the simulated world for the
  usual dual-stack probe (an IPv6 socket with `IPV6_V6ONLY` off binding the
  mapped IPv4 loopback, then listening and taking IPv4 clients) and for a
  cancelled accept racing a connect (#14).
- Conformance cases for FIN_WAIT holding the port and data after close
  freeing it (#9), and for the zero-linger reset, the non-zero close and the
  short value (#7).
- Conformance cases for an IPv4-mapped bind on IPv6-only and dual-stack
  sockets, TCP and UDP (#8), and for std stream and datagram I/O on sockets
  made through libc (#6).
- Seeded replay tests for TIME_WAIT under network faults: a partition that
  holds the FIN, one longer than FIN_WAIT's limit, and an explicit client
  port with extra latency (#15).
