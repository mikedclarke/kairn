#!/usr/bin/env bash
# The check that must pass before a release. Run it on `dev`; it stops at the
# first step that fails and says which one.
#
#   scripts/check.sh
#
# 1. The tree is clean, on `dev`, and level with `origin/dev`.
# 2. Every test in the workspace passes with the committed Cargo.lock.
# 3. No tracked file outside vendor/ holds an internal reference.
# 4. No tracked file outside vendor/ holds a private word. The words are one
#    pattern per line in `private-words` under info/ in the shared git folder,
#    which git never commits. Without that file the step says so and goes on.
# 5. The version agrees in Cargo.toml, Cargo.lock, CHANGELOG.md and
#    release-notes/.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"

STEP=
step() {
    STEP="$1"
    echo "==> step $STEP"
}
fail() {
    echo "check failed at step $STEP: $1" >&2
    exit 1
}

# Fail when `git grep` finds anything. It exits 1 when it finds nothing, which
# is the pass; anything above 1 is an error in the search itself.
search_is_empty() {
    local what="$1" status=0
    shift
    git grep -n -i -E "$@" -- . ':!vendor' || status=$?
    case "$status" in
        0) fail "the lines above hold $what" ;;
        1) ;;
        *) fail "the search for $what could not run" ;;
    esac
}

step "1 of 5 (clean tree, level with origin/dev)"
[ -z "$(git status --porcelain)" ] || {
    git status --short
    fail "the tree is not clean"
}
[ "$(git rev-parse --abbrev-ref HEAD)" = dev ] || fail "this is not the dev branch"
git fetch --quiet origin || fail "could not fetch from origin"
[ "$(git rev-parse HEAD)" = "$(git rev-parse origin/dev)" ] ||
    fail "dev is not level with origin/dev"

step "2 of 5 (tests)"
cargo test --workspace --locked || fail "the tests did not pass"

step "3 of 5 (internal references)"
# The brackets in /User[s]/ stop this line finding itself.
search_is_empty "an internal reference" -e "GDL-[0-9]|/User[s]/|ts\.net|100\.121\."

step "4 of 5 (private words)"
WORDS="$(git rev-parse --git-common-dir)/info/private-words"
# Blank lines are dropped: an empty pattern matches every line.
if [ -f "$WORDS" ] && PATTERNS="$(grep -v '^[[:space:]]*$' "$WORDS")"; then
    search_is_empty "a private word" -e "$PATTERNS"
else
    echo "private words not checked: $WORDS is missing or empty"
fi

step "5 of 5 (version)"
VERSION="$(awk '/^\[/ { on = ($0 == "[workspace.package]") }
    on && /^version = / { gsub(/"/, "", $3); print $3; exit }' Cargo.toml)"
[ -n "$VERSION" ] || fail "no version under [workspace.package] in Cargo.toml"
MANIFESTS="$(grep -l '^version\.workspace = true' crates/*/Cargo.toml)" ||
    fail "no crate takes the workspace version"
for manifest in $MANIFESTS; do
    crate="$(awk '/^name = / { gsub(/"/, "", $3); print $3; exit }' "$manifest")"
    locked="$(awk -v crate="\"$crate\"" '/^name = / { on = ($3 == crate) }
        on && /^version = / { gsub(/"/, "", $3); print $3; exit }' Cargo.lock)"
    [ "$locked" = "$VERSION" ] ||
        fail "Cargo.lock has $crate at ${locked:-no version}, Cargo.toml says $VERSION"
done
logged="$(awk '/^## / { print $2; exit }' CHANGELOG.md)"
[ "$logged" = "$VERSION" ] ||
    fail "the top of CHANGELOG.md is ${logged:-empty}, Cargo.toml says $VERSION"
[ -f "release-notes/$VERSION.md" ] || fail "release-notes/$VERSION.md does not exist"

echo "==> all checks passed for $VERSION"
