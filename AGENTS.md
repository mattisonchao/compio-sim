# Development rules

These rules apply to every change to compio-sim, whether a person or a coding agent makes it.

## Build and test

Run every task through [`just`](https://github.com/casey/just). Running `just` with no arguments lists the recipes.

| Command | What it does |
|---|---|
| `just check` | The gate for every change: formatting, clippy, the style checks, tests and docs, once with the default features and once with compio's polling driver |
| `just test [args]` | The tests with the default features, using the runner's default of 4 seeds |
| `just sim-test [seeds] [args]` | The tests with more seeds (64 by default), checking that each seed replays; on Linux with the simulated I/O backend (`--cfg compio_sim`), each test's seeds in parallel (one per CPU; `COMPIO_SIM_JOBS` overrides it). Built with the optimized `sim` profile, assertions on |
| `just sim-replay <seed> [filter]` | Run one seed again, exactly as it failed, built with the same `sim` profile |
| `just lint`, `just doc`, `just fmt` | Run one of the checks on its own |
| `just style` | The style checks on their own; see [Style](#style) |
| `just release-check` | Everything a release needs: the full check, 1000 seeds and a packaging dry run |

Prefer the recipes to raw cargo commands, so that local runs and CI use the same flags.

## Code

- **All code is original.** Don't copy or translate code, comments or tests from other simulators or test frameworks, or from any other project. Reading documentation and observing behaviour is fine. Don't add third-party license headers.
- **compio-sim is generic:** no names of the projects that use it in code, docs or tests.
- **Everything nondeterministic goes through the simulator.** Time comes from the virtual clock, and every random choice is drawn from the simulation's one generator (`compio_sim::rand`), so it ends up in the trace. Never call `std::time::Instant::now`, `SystemTime`, thread RNGs or hash-map iteration order where the result can affect what runs next.
- **Same seed, same run.** Every change keeps `COMPIO_SIM_CHECK_DETERMINISM=1` passing. A new source of choices records an `Event` in the trace.
- **Errors** are defined with `thiserror`.
- **Dependencies** are declared once, under `[workspace.dependencies]` in the root `Cargo.toml`. Crates take them with `{ workspace = true }` and inherit the workspace lints.
- **Public API stays small.** Add an item only when a test or user needs it. Enums and configuration that are expected to grow are marked `#[non_exhaustive]`.

## Style

We follow [Google's Rust style guide](https://google.github.io/styleguide/rustguide.html) on top of rustfmt and clippy, with the API conventions in [style/api.md](style/api.md). `just style` checks what tools can check: clippy's style lints on both backends, the accessor names and module files (`style/audit.sh`), file sizes and test placement (`style/file-size.sh`) and, with a nightly toolchain, the import granularity in `style/rustfmt.toml`. It runs as part of `just check`.

The rules in brief:
- **Imports:** one module per `use` line, with no `::` inside `{}`. No glob imports, except `use super::*` in a test module and `use Enum::*` inside a function about that enum.
- **Unsafe:** only where there is no safe way, wrapped in a safe function. Each `unsafe` block and impl gets a `// SAFETY:` comment, and each `unsafe fn` a `# Safety` section.
- **Panics:** a panic is a bug. Outside tests, use `expect("why it can't fail")` instead of `unwrap()`. Document `# Panics` on public functions that can panic, and give `assert!` a message that says more than its condition.
- **APIs:** borrow (`&str`, `&[T]`, `Option<&T>`) rather than clone to please the borrow checker. Use an enum instead of a `bool` parameter whose meaning is unclear at the call site. Implement standard traits (`Default`, `From`, `FromStr`, `Display`) instead of methods that look like them. Mark error types and results that must be used `#[must_use]`, and public enums and options structs that may grow `#[non_exhaustive]`.
- **Names:** `new`, `try_new` and `from_*` constructors; `foo`, `foo_mut`, `set_foo`, `take_foo` and `with_foo` accessors, never `get_foo`; extension traits end in `Ext`; no abbreviations a newcomer wouldn't know. [style/api.md](style/api.md) has the full rules for getters, setters, builders and fields.
- **Module files:** `lib.rs` and `mod.rs` hold declarations only: docs, `mod` and `pub use` lines, public trait definitions and type aliases. Code lives in files named after the type or the part of the module it implements ([style/api.md](style/api.md#module-files)).
- **File size:** `style/file-size.sh` checks these rules in every crate's `src/` and `tests/`:
  - A code file has at most 500 lines and a test file at most 800, counted with `wc -l`, docs and comments included. A test file is a `tests.rs` or any file under a `tests/` directory.
  - A module over the limit is split into one submodule per responsibility (`world/net/bind.rs`, `world/net/connect.rs`), never into numbered parts.
  - The unit tests of `bar.rs` live in `bar/tests.rs`, declared with `#[cfg(test)] mod tests;`. A code file has no inline test module and no `#[test]`.
  - A split keeps each item as private as it can be (`pub(super)` or `pub(in crate::...)` before `pub(crate)`) and keeps public paths with `pub use`.
- **Code:** write out the type for `.into()`, `.parse()` and long iterator chains. Prefer `if let` and `let else` to a check followed by `unwrap`. No `Iterator::for_each`. Write a macro only when a function can't do the job.

compio-sim's exceptions, where the simulator needs them:
- **`Rc`, `RefCell` and `Cell` are the norm** (the guide says to avoid them). A simulation runs on one thread, and its world, runtimes and processes share state only with each other.
- **Locks and atomics** appear only where a libc hook can reach state from any thread: the virtual clock, and the set of fds the simulation owns. The runner also counts, in an atomic, the seeds running at once across the test harness's threads, and its extra workers wait for a free slot with `thread::park_timeout`. Each has an `#[allow]` and a comment saying why.
- **Real clocks, sleeps and threads** (`Instant::now`, `SystemTime::now`, `thread::sleep`, `thread::spawn`) appear only where compio-sim deals with the real machine. That covers the virtual clock's origin, the self-test of libc interposition and the grace period for real I/O, plus tests that check how a simulation treats them. Each use has an `#[allow]` with its reason.
- **`catch_unwind` is used in three places**, plus tests that check a panic leaves a simulation. The runner catches a failing seed's panic to report the seed. `Sim::block_on` catches a panic to tear the runtime down before it re-raises the panic. The libc hooks catch panics so they never unwind into C.
- **`unsafe` is denied crate-wide** and allowed only where C types need it: the modules that interpose libc and read ELF symbols, and the zeroed `stat` and socket address structs the world fills in.
- **Cargo's layout** (`src/`, `tests/`), not the guide's flat Chromium layout.
- **Tests use `#[test]` and `#[compio_sim::test]`**, not a framework of their own.

## Commits

- Keep commits small, with one logical change each. Start the message with the area it touches (`sim: ...`, `runner: ...`, `docs: ...`, `build: ...`).
- Sign off every commit with `git commit -s`.
- Don't add `Co-Authored-By` trailers or "generated with" lines.
- Main always builds and passes `just check`.

## Docs

- User-facing guides and examples live in `skills/`. Each topic gets its own folder with a `SKILL.md`, which starts with `name` and `description` frontmatter and then gives a short guide.
- API documentation lives in rustdoc. Every public item is documented.
- Keep the README short: why the project exists, its status, compatibility, install, contributing and license.
- `CHANGELOG.md` lists what each release adds or changes, starting with 0.3.0; GitHub Releases also generates notes from the commits.

## Releases

- Versions ship in order: 0.1, 0.2, and so on.
- A release that adds a feature is the next minor version. Patch versions only fix bugs.
- A version ships only when every feature planned for it is implemented and tested. A release is never only a version bump.
- Each compio-sim version supports one compio minor version. The README records which one.
- Patch versions release themselves: once a day, if the published crates changed since the last tag, `.github/workflows/patch-release.yml` bumps the version on the maintenance branch (`0.4.x`), runs `just release-check` and the simulated-I/O and conformance suites, publishes the crates and tags them. Its scripts are in `release/`. Describe each fix in `CHANGELOG.md` under `## <next version> (unreleased)`; that section becomes the release notes. A change of the compio pin also needs a new row in the README's compatibility table.
- The workflow publishes through crates.io Trusted Publishing, since the repository keeps no crates.io token.
- Publish minor versions by hand with `just publish` (dependencies first), then push the `v*` tag. The tag opens the GitHub release if it does not exist yet.
