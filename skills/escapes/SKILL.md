---
name: escapes
description: Find code that goes around compio to the real machine during a simulated test (std::fs, unmodelled sockets, threads, DNS, sleeps), and allow or silence it. Use when a run fails with an escape, or when porting code to compio-sim.
---

# Escapes

With `RUSTFLAGS="--cfg compio_sim"` on Linux, compio's sockets and files run on the simulated world. Code that goes around compio would still reach the kernel and make the run depend on the machine. While a simulation runs on the thread, these libc calls are caught:

| Call | Made by, for example |
|---|---|
| `socket` for a kind of socket the world does not model (`AF_NETLINK`, `SOCK_RAW`, ...), `socketpair`, and `bind`, `connect` on a real socket made inside | `socket2`, `std::os::unix::net::UnixStream::pair` |
| `open64`, `openat`, `openat64` (reported as `open`) | `std::fs` |
| `pthread_create` | `std::thread::spawn` |
| `syscall(SYS_io_uring_setup)` (reported as `io_uring_setup`), and `SYS_io_uring_enter`, `SYS_io_uring_register` on a ring made inside (`io_uring_enter`, `io_uring_register`) | a copy of compio, or the `io-uring` crate, that is not the simulated compio |
| `getaddrinfo` | `ToSocketAddrs` for host names |
| `fdopen` on a simulated socket | C code that wraps a socket in a `FILE*` (stdio would read and write past the world) |
| `nanosleep`, `clock_nanosleep` | `std::thread::sleep` |
| `stat`, `lstat`, `fstatat`, `statx` and their `64` forms (reported as `stat`) | `std::fs::metadata`, `Path::exists` |
| `mkdir`, `mkdirat` (`mkdir`) | `std::fs::create_dir` |
| `unlink`, `unlinkat` (`unlink`) | `std::fs::remove_file` |
| `rename`, `renameat` (`rename`) | `std::fs::rename` |
| `flock`, and `fcntl` lock commands (`lock`) | `File::lock`, `fd-lock` |
| `read`, `pread`, `readv`, `write`, `pwrite`, `writev` and their `64` forms (`read`, `write`), and `fstat` through `statx` (`stat`), on a real fd made inside the simulation | a `std::fs::File` opened inside |

Child processes and signals are not intercepted. `std::process::Command`, `fork`, `posix_spawn`, `system` and `popen` start a real process, and `kill` signals real ones, with no report: what a child does and how long it takes are not the seed's, so a seed that runs one may not replay on its own. Run such helpers before the simulation starts, or behind an interface the test can replace. `process::kill` is not a signal, and no handler runs for it.

Sockets made through libc are not escapes: `socket` for an IPv4, IPv6 or Unix stream or datagram socket creates a simulated socket, and `bind`, `listen`, `connect` and the socket options on it go to the world, so a listener built with `socket2` or `std::net` and handed to compio with `from_std` runs on the simulated network. A blocking `connect` (`std::net::TcpStream::connect`) stops the whole simulation until the handshake ends, so prefer compio's connect where the network may be slow.

I/O through libc on such a socket goes to the world as well: `send`, `recv` and their `to`, `from` and `msg` forms, `read`, `write`, `readv`, `writev` and `shutdown`, so `std::net` reads and writes work. A blocking call waits only for packets already on the network. If it would wait for another task instead (a reply the server task has not sent yet), it fails the run as an escape named after the call (`recv`, `read`, ...), since no task runs while the thread blocks; with `MSG_DONTWAIT` it fails with `EAGAIN`. `accept`, `accept4`, `sendmmsg` and `recvmmsg` on a simulated socket are always escapes. Both reports say to hand the socket to compio with `from_std`, which serves all of these without blocking the simulation.

By default, the first escape fails the run. The call returns `EPERM` (a sleep returns at once). compio-sim prints the call and a backtrace, and `Sim::block_on` returns `Error::Escape`:

```text
compio-sim: `open` ("/etc/hosts") reached the real machine from inside the simulation
   ...
  12: my_crate::config::load
             at ./src/config.rs:40:5
```

Fix it by using compio's API (`compio::fs`, `compio::net`, `compio::runtime::spawn_blocking`), which the simulation serves. Under `--cfg compio_sim` a `spawn_blocking` closure runs inline on the simulation thread, so it must not wait on other tasks, sockets or timers: the run would hang. If the call is really wanted, allow it or only warn:

```rust
let mut builder = compio_sim::Builder::new();
builder.escapes(compio_sim::Escapes::fail().allow("open")); // read a fixture
// or: builder.escapes(compio_sim::Escapes::warn());        // print once per call, let all through
```

These are not escapes:

- reads and writes on stdin, stdout and stderr;
- the simulation driver's own placeholder and epoll fds;
- reads and writes on fds opened outside any simulation;
- anything before or after a simulation runs on the thread;
- work inside `compio_sim::outside_simulation`.

A real fd counts as made inside the simulation when its `open` or `socket` escape was allowed or only warned about, so allowing `"open"` alone still reports the first read of that file. Allow the reported name (`"read"`, `"write"`, `"stat"`) to let that through too. Reads and writes on any other fd are not escapes, including files opened before the simulation started.

Not yet caught: real fds made with `pipe`, `dup`, `eventfd`, or `accept` on a real listener, `fstat` through `fstat` itself, `opendir`, `chmod`, `truncate`, `symlink`, `renameat2`, `access`, `utimensat`, `chown`, `mkfifo`, and calls made by raw system calls (for example rustix's Linux backend). On 0.4.x the path calls among them reach the host's file system: on a simulated path they fail with `ENOENT` or act on a host file of the same name (`mkfifo` makes a real FIFO there); for simulated files use compio's `fs` instead (#263).

On 0.4.x, file calls made through libc on a simulated file's fd (`fsync`, `fdatasync`, `ftruncate`, `fallocate`, `fstat`, `lseek`, `pread`, `mmap`, `fchmod`) reach the fd's placeholder pipe, not the simulated disk: they fail with `EINVAL`, `EBADF` or `ESPIPE`, `fstat` describes an empty FIFO, and `fchmod` succeeds without changing the file. Use compio's `File` methods instead (#197).
