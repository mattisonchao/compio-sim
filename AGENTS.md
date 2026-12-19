# Development rules

These rules apply to every change to compio-sim, whether a person or a coding agent makes it.

## Build and test

Run every task through [`just`](https://github.com/casey/just). Running `just` with no arguments lists the recipes.

| Command | What it does |
|---|---|
| `just check` | The gate for every change: formatting, clippy, tests and docs, once with the default features and once with compio's polling driver |
| `just test [args]` | The tests with the default features, using the runner's default of 4 seeds |
| `just sim-test [seeds] [args]` | The tests with more seeds (64 by default), checking that each seed replays |
| `just sim-replay <seed> [filter]` | Run one seed again, exactly as it failed |
| `just lint`, `just doc`, `just fmt` | Run one of the checks on its own |
| `just release-check` | Everything a release needs: the full check, 1000 seeds and a packaging dry run |

Prefer the recipes to raw cargo commands, so that local runs and CI use the same flags.

## Code

- **All code is original.** Don't copy or translate code, comments or tests from other simulators or test frameworks, or from any other project. Reading documentation and observing behaviour is fine. Don't add third-party license headers.
- **Everything nondeterministic goes through the simulator.** Time comes from the virtual clock, and every random choice is drawn from the simulation's one generator (`compio_sim::rand`), so it ends up in the trace. Never call `std::time::Instant::now`, `SystemTime`, thread RNGs or hash-map iteration order where the result can affect what runs next.
- **Same seed, same run.** Every change keeps `COMPIO_SIM_CHECK_DETERMINISM=1` passing. A new source of choices records an `Event` in the trace.
- **Errors** are defined with `thiserror`.
- **Dependencies** are declared once, under `[workspace.dependencies]` in the root `Cargo.toml`. Crates take them with `{ workspace = true }` and inherit the workspace lints.
- **Public API stays small.** Add an item only when a test or user needs it. Enums and configuration that are expected to grow are marked `#[non_exhaustive]`.

## Commits

- Keep commits small, with one logical change each. Start the message with the area it touches (`sim: ...`, `runner: ...`, `docs: ...`, `build: ...`).
- Sign off every commit with `git commit -s`.
- Don't add `Co-Authored-By` trailers or "generated with" lines.
- Main always builds and passes `just check`.

## Docs

- User-facing guides and examples live in `skills/`. Each topic gets its own folder with a `SKILL.md`, which starts with `name` and `description` frontmatter and then gives a short guide.
- API documentation lives in rustdoc. Every public item is documented.
- Keep the README short: why the project exists, its status, compatibility, install, contributing and license.
- There is no changelog file. GitHub Releases generates release notes from the commits.

## Releases

- Versions ship in order: 0.1, 0.2, and so on.
- A version ships only when every feature planned for it is implemented and tested. A release is never only a version bump.
- Each compio-sim version supports one compio minor version. The README records which one.
- Pushing a `v*` tag publishes the crates and creates the GitHub release.
