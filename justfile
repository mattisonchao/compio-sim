# Tasks for building, testing and releasing compio-sim. Run `just` to list them.
# CI calls these same recipes.

set shell := ["bash", "-euo", "pipefail", "-c"]

# Build with compio's polling driver instead of io_uring.
polling := "--no-default-features --features compio-sim/macros,compio-sim/polling"
# Crates published to crates.io, dependencies first.
published := "compio-sim-buggify compio-sim-macros compio-sim"

# List the recipes.
default:
    @just --list

# Format the code.
fmt:
    cargo fmt --all

# Check the formatting without changing any file.
fmt-check:
    cargo fmt --all --check

# Run clippy with the default features, treating warnings as errors.
lint:
    cargo clippy --workspace --all-targets -- -D warnings

# Run clippy with the polling driver.
lint-polling:
    cargo clippy --workspace --all-targets {{polling}} -- -D warnings

# Run the tests with the default features (4 seeds per simulated test).
test *args:
    cargo test --workspace {{args}}

# Run the tests with the polling driver.
test-polling *args:
    cargo test --workspace {{polling}} {{args}}

# Run every simulated test over more seeds, each seed twice to check it replays, e.g. `just sim-test 1000`.
sim-test seeds="64" *args:
    COMPIO_SIM_SEEDS={{seeds}} COMPIO_SIM_CHECK_DETERMINISM=1 cargo test --workspace {{args}}

# Replay one seed, e.g. `just sim-replay 17 retries`.
sim-replay seed *args:
    COMPIO_SIM_SEED={{seed}} COMPIO_SIM_CHECK_DETERMINISM=1 cargo test --workspace {{args}}

# Build the API docs, treating warnings as errors.
doc:
    RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps

# The gate every change must pass.
check: fmt-check lint lint-polling test test-polling doc

# Check that every published crate packages.
publish-check:
    cargo publish --dry-run --workspace

# Publish to crates.io, dependencies first (needs CARGO_REGISTRY_TOKEN).
publish:
    for crate in {{published}}; do cargo publish -p "$crate"; done

# Everything a release must pass: the full check, 1000 seeds and packaging.
release-check: check (sim-test "1000") publish-check

# Run the op-level conformance suite on both compio drivers.
conformance *args:
    cargo test -p compio-sim-conformance --features polling {{args}}

# Run clippy on the simulated backend (`--cfg compio_sim`, Linux only).
lint-sim:
    RUSTFLAGS="--cfg compio_sim" cargo clippy --workspace --all-targets -- -D warnings

# Run the tests on the simulated backend (`--cfg compio_sim`, Linux only).
test-sim *args:
    RUSTFLAGS="--cfg compio_sim" cargo test --workspace {{args}}

# Run the conformance suite on the simulated backend (`--cfg compio_sim`).
conformance-sim *args:
    RUSTFLAGS="--cfg compio_sim" cargo test -p compio-sim-conformance {{args}}

# Lints from Google's Rust style guide (see AGENTS.md): on every target...
style_lints := "-W clippy::undocumented_unsafe_blocks -W clippy::wildcard_imports -W clippy::exhaustive_enums -W clippy::needless_for_each -W clippy::disallowed_methods -W clippy::disallowed_types -W clippy::fn_params_excessive_bools"
# ...and on library code only, where tests may unwrap.
style_lib_lints := "-W clippy::unwrap_used -W clippy::missing_panics_doc -W clippy::must_use_candidate -W clippy::return_self_not_must_use"

# Report style-guide findings: clippy's style lints on both backends, the accessor names, and the nightly rustfmt options.
style:
    -CLIPPY_CONF_DIR=style cargo clippy --workspace --all-targets -- {{style_lints}}
    -CLIPPY_CONF_DIR=style cargo clippy --workspace --lib -- {{style_lints}} {{style_lib_lints}}
    -RUSTFLAGS="--cfg compio_sim" CLIPPY_CONF_DIR=style cargo clippy --workspace --all-targets -- {{style_lints}}
    -RUSTFLAGS="--cfg compio_sim" CLIPPY_CONF_DIR=style cargo clippy --workspace --lib -- {{style_lints}} {{style_lib_lints}}
    -style/accessors.sh
    -@if command -v rustup >/dev/null && rustup toolchain list | grep -q nightly; then \
        cargo +nightly fmt --all --check -- --config-path style/rustfmt.toml; \
    else echo "style: install a nightly toolchain with rustup to check the nightly-only rustfmt options"; fi
