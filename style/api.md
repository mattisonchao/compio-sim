# API conventions

The shape of compio-sim's public API. These rules sit on top of [Google's Rust style guide](https://google.github.io/styleguide/rustguide.html) and the [Rust API guidelines](https://rust-lang.github.io/api-guidelines/naming.html), and match the conventions grpc-compio uses, so code that drives both reads the same.

## Module files

`lib.rs` and every `mod.rs` are declarations only. They may hold:
- the module's doc comment;
- `mod` declarations and `pub use` re-exports;
- public trait definitions;
- type aliases.

Everything with behavior lives elsewhere: `impl` blocks, functions, structs and enums, statics and constants. Put it in a file named after the type or the part of the module it implements (`world/state.rs`, `workload/spec.rs`). A trait's provided methods stay short.

Opening a module file then shows the module's API and nothing else, and changing how something works never touches the file that declares it.

One exception: a proc-macro crate (`compio-sim-macros`) must define its macros in `lib.rs`, so the entry points stay there and delegate to other files.

## Kinds of API

compio-sim has four kinds of public items, and each follows its own pattern:

| Kind | Shape | Examples |
|---|---|---|
| Free functions on the running simulation | a module of verbs that act on the current simulation | `machine::kill(m)`, `net::partition(a, b)`, `time::elapsed()`, `rand::below(n)` |
| Handles | small `Copy` types whose methods take `self` | `Machine`, `Process`, `Datacenter`, `Disk` |
| Builders and options | setters that chain, then a finishing call | `Builder`, `process::Builder`, `TestSpec`, `DiskFaults`, `Attrition` |
| Records | plain data a call returns | `TraceEntry`, `Divergence`, `Escape`, `Drawn` |

## Getters

| Kind | Shape | Example |
|---|---|---|
| Read a value | `foo(&self) -> &T`, or `-> T` when `T: Copy` | `sim.seed()`, `trace.events()`, `machine.ip()` |
| Mutable access | `foo_mut(&mut self) -> &mut T` | |
| Boolean | `is_foo()` or `has_foo()`, named for the positive case | `disk.is_crashed()`, `machine::is_up(m)` |
| Maybe missing | `foo(&self) -> Option<T>` | `process::current()`, `cx.knob(name)` |

- **No `get_` prefix.**
- **A getter never panics.** A value that can be missing comes back as `Option`, and a read that can fail as `Result`. A function that panics because it was called outside a simulation is not a getter; it documents that under `# Panics`.

## Setters

| Kind | Shape | Example |
|---|---|---|
| On a value or handle | `set_foo(&mut self, value)`, or `set_foo(self, value)` on a handle | `disk.set_faults(f)`, `time::set_clock_skew(m, ns)` |
| Take a value out | `take_foo(&mut self) -> Option<T>` | |
| On a builder | `foo(value)`, with no `set_` or `with_` prefix | `Builder::new().seed(7)`, `TestSpec::new().duration(d)` |
| Copy with a change | `with_foo(self, value) -> Self`, on value types that aren't builders | |

- **Builders consume and return `Self`**, so they chain, with one exception: `compio_sim::Builder` takes and returns `&mut Self`. The runner hands a `&mut Builder` to `Test::configure`, and a test adjusts it in place there.
- **Argument types are the same everywhere:**
  - an optional setting takes `impl Into<Option<T>>`, where `None` means off (`time_limit(None)`, `connect_timeout(Duration::from_secs(5))`);
  - durations are `Duration`, probabilities are `f64` in `0.0..=1.0`, and ranges of durations are a `min, max` pair;
  - on or off is a `bool` argument (`Attrition::new().datacenters(true)`), not a method with no argument. When a `bool` would be unclear at the call site, use an enum.
- **An options type may show its settings as public fields** for reading when its builder setters already take the bare names (`DiskFaults::fsync_failure`). Such a type is `#[non_exhaustive]`, so it is still built through its setters.

## Constructors and conversions

- **Constructors:** `new` is the main one; `try_new` when it can fail; `from_*` builds from another form (`Disk::from_machine`). `current()` returns the handle for the code that is running (`Disk::current()`, `process::current()`).
- **Presets** are named constructors that read better than `new` plus setters, such as `Faults::none()`, `Escapes::warn()` or `Group::all()`. When a preset is also the natural default, implement `Default` as well.
- **Conversions:** `as_*` is a cheap borrow, `to_*` an owned or costly copy, `into_*` consumes. Implement `From`, `TryFrom`, `FromStr`, `Display` and the other standard traits instead of methods that look like them, and don't name a method after a standard trait's method (`hash`, `eq`, `cmp`) unless it implements that trait.

## Fields

- **Private fields with accessors** are the default.
- **Public fields** only on records and on options types as above. They are `#[non_exhaustive]` when they may grow.
- **No public tuple fields** (`Foo(pub T)`) on types that may grow. The runner's adapters `AsyncTest` and `SpecTest` are the exception: each wraps exactly one test function, and `#[compio_sim::test]` builds them.

## Errors

- Errors are `thiserror` types named `Error` or `*Error`, marked `#[non_exhaustive]` and `#[must_use]`.
- A run that fails returns `Error`; a misused API (a call outside a simulation, a machine that doesn't exist) panics with a message that starts with `compio-sim:` and is documented under `# Panics`.
