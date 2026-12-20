#!/usr/bin/env bash
# Report accessor names that break style/api.md: a `get_` prefix, and
# `set_`/`with_` prefixes on builder methods that take and return the builder.
# Report-only output, one `path:line: text` per finding; exits 1 if any.
set -euo pipefail
cd "$(dirname "$0")/.."
found=0
files=$(git ls-files '*.rs')
report() {
    local what=$1 pattern=$2
    local hits
    hits=$(grep -nE "$pattern" $files || true)
    if [[ -n $hits ]]; then
        echo "== $what"
        echo "$hits"
        found=1
    fi
}
report "get_ prefix" '^\s*(pub(\([a-z]+\))? )?fn get_[a-z0-9_]*'
report "builder setter with set_/with_ prefix" 'fn (set|with)_[a-z0-9_]*\((&?mut )?self\b.*-> (&mut )?Self'
exit $found
