#!/usr/bin/env bash
# Checks the file rules of AGENTS.md: a code file has at most 500 lines and a
# test file at most 800, and unit tests live in `bar/tests.rs`, not inline in
# a code file. A test file is a `tests.rs` or any file under a `tests/`
# directory. Covers the `src/` and `tests/` trees of every crate. Prints one
# finding per line under its rule, and exits 1 if there is any.
set -euo pipefail
cd "$(dirname "$0")/.."
code_limit=500
test_limit=800
found=0
too_long=""
inline=""
while IFS= read -r f; do
    case $f in
        target/* | */target/* | design/*) continue ;;
    esac
    case /$f in
        */src/* | */tests/*) ;;
        *) continue ;;
    esac
    case /$f in
        */tests/* | */tests.rs) is_test=1 limit=$test_limit ;;
        *) is_test=0 limit=$code_limit ;;
    esac
    lines=$(wc -l <"$f" | tr -d ' ')
    if ((lines > limit)); then
        too_long+="$f: $lines lines (limit $limit)"$'\n'
    fi
    if ((is_test == 0)); then
        # An inline test: a `#[cfg(test)]` module with a body, or a `#[test]`
        # function. A `#[test]` a macro_rules! body emits belongs to the
        # caller's tests, so lines inside a macro_rules! are skipped.
        hits=$(awk '
            /^[[:space:]]*(pub(\([^)]*\))? )?macro_rules!/ { in_macro = 1 }
            in_macro && /^}/ { in_macro = 0; next }
            in_macro { next }
            /^[[:space:]]*#\[cfg\(.*[(, ]test[,)].*\)\][[:space:]]*$/ { cfg_test = NR; next }
            cfg_test == NR - 1 && /^[[:space:]]*(pub(\([^)]*\))? )?mod [A-Za-z0-9_]+[[:space:]]*\{/ {
                print FILENAME ":" NR ": " $0
            }
            /^[[:space:]]*#\[([a-z_]+::)*test(\(.*\))?\]/ { print FILENAME ":" NR ": " $0 }
        ' "$f")
        if [[ -n $hits ]]; then
            inline+="$hits"$'\n'
        fi
    fi
done < <(git ls-files '*.rs')
if [[ -n $too_long ]]; then
    echo "== file too long (split it by responsibility)"
    printf '%s' "$too_long"
    found=1
fi
if [[ -n $inline ]]; then
    echo "== inline test in a code file (move it to bar/tests.rs)"
    printf '%s' "$inline"
    found=1
fi
exit $found
