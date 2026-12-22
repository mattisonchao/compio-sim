#!/usr/bin/env bash
# Commit the version bump of a patch release: release/bump.sh VERSION DATE
#
# The same commit and arguments always give the same files, so that the
# workflow publishes exactly what it tested.
set -euo pipefail
cd "$(git rev-parse --show-toplevel)"

new=${1:?usage: release/bump.sh VERSION DATE}
date=${2:?usage: release/bump.sh VERSION DATE}
old=$(sed -n 's/^version = "\(.*\)"$/\1/p' Cargo.toml | head -n 1)
old_re=${old//./\\.}
new_re=${new//./\\.}

# Manifests, and the snippets that show the version.
sed -i "s/\"$old_re\"/\"$new\"/" Cargo.toml
cargo update --quiet --workspace
git ls-files -z README.md 'skills/*.md' \
    | xargs -0 sed -i "s/\"$old_re\"/\"$new\"/g; s/compio-sim $old_re\b/compio-sim $new/g"

# The compatibility table: extend the newest row, unless the new version has a
# row of its own, which a change of the compio pin needs.
if ! grep -qE "^\| ([0-9.]+ to )?$new_re \|" README.md; then
    pin=$(sed -n 's/^compio = .*version = "\([^"]*\)".*/\1/p' Cargo.toml)
    if ! grep -E "^\| ([0-9.]+ to )?$old_re \|" README.md | grep -qF "$pin"; then
        echo "README.md: add a compatibility row for $new (compio $pin)" >&2
        exit 1
    fi
    sed -i -E "s/^\| ([0-9.]+) to $old_re \|/| \1 to $new |/; s/^\| $old_re \|/| $old to $new |/" README.md
fi

# The changelog: date the unreleased section. Without one, list the commits.
if grep -qE "^## ($new_re \(unreleased\)|Unreleased)$" CHANGELOG.md; then
    sed -i -E "s/^## ($new_re \(unreleased\)|Unreleased)$/## $new ($date)/" CHANGELOG.md
elif grep -qiE '^## .*unreleased' CHANGELOG.md; then
    echo "CHANGELOG.md: the unreleased section is not for $new" >&2
    exit 1
else
    section=$(mktemp)
    {
        printf '## %s (%s)\n\n### Changed\n\n' "$new" "$date"
        git log --no-merges --format='- %s' "v$old..HEAD"
        echo
    } >"$section"
    line=$(grep -n -m 1 '^## ' CHANGELOG.md | cut -d: -f1)
    sed -i "$((line - 1))r $section" CHANGELOG.md
    rm "$section"
fi

git commit --quiet --all --signoff -m "build: version $new"
