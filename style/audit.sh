#!/usr/bin/env bash
# Checks the rules of style/api.md that clippy can't: accessor names, and
# lib.rs and mod.rs files that hold declarations only. Prints one
# `path:line: text` per finding under its rule, and exits 1 if there is any.
set -euo pipefail
cd "$(dirname "$0")/.."
found=0
report() {
    local what=$1 pattern=$2
    shift 2
    local hits
    hits=$(grep -nE "$pattern" "$@" /dev/null || true)
    if [[ -n $hits ]]; then
        echo "== $what"
        echo "$hits"
        found=1
    fi
}
# No mapfile: macOS ships bash 3.2.
sources=()
while IFS= read -r f; do sources+=("$f"); done < <(git ls-files '*.rs')
report "getter with a get_ prefix" \
    '^\s*(pub(\([a-z]+\))? )?fn get_[a-z0-9_]*' "${sources[@]}"
report "builder setter with a set_ or with_ prefix" \
    'fn (set|with)_[a-z0-9_]*\((&?mut )?self\b.*-> (&mut )?Self' "${sources[@]}"
# A proc-macro crate must define its macros in lib.rs.
modules=()
while IFS= read -r f; do modules+=("$f"); done < <(git ls-files '*lib.rs' '*mod.rs' | grep -v '^compio-sim-macros/src/lib.rs$')
report "code in a module file (move it to a file named after it)" \
    '^(pub(\([a-z]+\))? )?((async |const |unsafe )*fn|impl|struct|enum|static|const|union) |^impl\b|^(macro_rules|thread_local)!' \
    "${modules[@]}"
exit $found
