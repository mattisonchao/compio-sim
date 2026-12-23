#!/usr/bin/env bash
# Decide whether the checked-out maintenance branch needs a patch release.
#
# Prints `key=value` lines for a workflow's outputs:
#   version  the version to release, empty when there is nothing to release
#   ref      the commit to release it from
#   bump     whether that commit still needs its version bump
#
# Needs the whole history and the tags.
set -euo pipefail
cd "$(git rev-parse --show-toplevel)"

# What ends up in the published crates. A commit that changes only something
# else, such as a workflow, would release the same crates again.
published=(compio-sim compio-sim-buggify compio-sim-macros Cargo.toml README.md)

current=$(sed -n 's/^version = "\(.*\)"$/\1/p' Cargo.toml | head -n 1)
if [[ ! "$current" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]]; then
    echo "unexpected workspace version '$current'" >&2
    exit 1
fi

if ! git rev-parse -q --verify "refs/tags/v$current" >/dev/null; then
    # A release that stopped after its version bump: finish it, from the commit
    # that bumped it, as some of its crates may be published already.
    ref=$(git log -1 --format=%H -G"^version = \"${current//./\\.}\"\$" -- Cargo.toml)
    echo "version=$current"
    echo "ref=${ref:?no commit sets version $current}"
    echo "bump=false"
elif git diff --quiet "v$current" HEAD -- "${published[@]}"; then
    echo "nothing to release since v$current" >&2
    echo "version="
else
    echo "version=${current%.*}.$((${current##*.} + 1))"
    echo "ref=$(git rev-parse HEAD)"
    echo "bump=true"
fi
