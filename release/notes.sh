#!/usr/bin/env bash
# Print the changelog section of a version: release/notes.sh VERSION
set -euo pipefail
cd "$(git rev-parse --show-toplevel)"

awk -v heading="## ${1:?usage: release/notes.sh VERSION} (" '
    /^## / { found = index($0, heading) == 1; next }
    found
' CHANGELOG.md
