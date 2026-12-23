#!/usr/bin/env bash
# Publish the crates, dependencies first, skipping those already published, so
# that a release that stopped halfway can be finished: release/publish.sh VERSION
#
# Needs CARGO_REGISTRY_TOKEN. The crates are not built again: the release
# checks already built the packages of this commit.
set -euo pipefail
cd "$(git rev-parse --show-toplevel)"

version=${1:?usage: release/publish.sh VERSION}

is_published() {
    local index
    # A crate that is not in the index is an error, not an unpublished one.
    index=$(curl -fsS --retry 5 "https://index.crates.io/co/mp/$1")
    grep -qF "\"vers\":\"$version\"" <<<"$index"
}

for crate in compio-sim-buggify compio-sim-macros compio-sim; do
    if is_published "$crate"; then
        echo "$crate $version is published already"
    else
        # Waits until the version is in the index.
        cargo publish --locked --no-verify -p "$crate"
    fi
done
