#!/usr/bin/env bash
# Tests `release.sh ffi-unreleased`, the gate that keeps wrapper releases from
# shipping calls to FFI API that no published moq-ffi has, and `release.sh create`'s
# notes and create fallback against a fake `gh`.
set -euo pipefail

release="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)/release.sh"

tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT
cd "$tmp"

git init -q
git config user.email test@example.com
git config user.name test
git config commit.gpgsign false
git config tag.gpgsign false

mkdir -p rs/moq-ffi py
echo a >rs/moq-ffi/lib.rs
git add . && git commit -qm init
git tag moq-ffi-v0.1.0

expect() {
    local want="$1"
    local version="$2"
    local out="$tmp/output"
    : >"$out"
    GITHUB_OUTPUT="$out" "$release" ffi-unreleased "$version" >/dev/null
    local got
    got=$(cat "$out")
    if [[ "$got" != "unreleased=$want" ]]; then
        echo "ffi-unreleased $version: want unreleased=$want, got '$got'" >&2
        exit 1
    fi
}

expect false 0.1.0

# Changes outside rs/moq-ffi don't affect the published bindings.
echo b >py/wrapper.py
git add . && git commit -qm wrapper
expect false 0.1.0

# A version bumped but not yet tagged means its release is mid-flight.
expect true 0.2.0

# FFI changes merged after the tag, before the next release.
echo b >rs/moq-ffi/lib.rs
git add . && git commit -qm ffi
expect true 0.1.0

echo "release.sh ffi-unreleased: ok"

# A fake gh: `api` prints a generated body of $NOTES_LEN characters, `release view`
# succeeds once $tmp/exists is present, and `release create` records its notes
# file, failing when $CREATE_FAILS is set.
mkdir -p "$tmp/bin" "$tmp/artifacts"
echo asset >"$tmp/artifacts/a.tar.gz"
cat >"$tmp/bin/gh" <<'GH'
#!/usr/bin/env bash
case "$1 $2" in
    "api repos/"*) head -c "$NOTES_LEN" /dev/zero | tr '\0' x ;;
    "release view") [[ -e "$FAKE/exists" ]] ;;
    "release edit")
        printf '%s\n' "$@" >"$FAKE/edit-args"
        ;;
    "release create")
        printf '%s\n' "$@" >"$FAKE/args"
        while [[ $# -gt 0 ]]; do
            [[ "$1" == --notes-file ]] && cp "$2" "$FAKE/notes"
            shift
        done
        [[ -z "${CREATE_FAILS:-}" ]] ;;
    *) exit 0 ;;
esac
GH
chmod +x "$tmp/bin/gh"

create() {
    PATH="$tmp/bin:$PATH" FAKE="$tmp" GITHUB_REPOSITORY=moq-dev/moq RELEASE_TAG="${1:-moq-cli}-v0.22.0" \
        RELEASE_TITLE="moq-cli v0.22.0" RELEASE_PREV_TAG=moq-cli-v0.14.20 "$release" create "$tmp/artifacts" >/dev/null 2>&1
}

NOTES_LEN=10 create
[[ "$(cat "$tmp/notes")" == xxxxxxxxxx ]] || {
    echo "create: short notes not kept" >&2
    exit 1
}

for component in moq-ffi libmoq moq-gst c cpp swift-ffi; do
    rm -f "$tmp/exists"
    NOTES_LEN=10 create "$component"
    grep -qx -- '--latest=false' "$tmp/args" || {
        echo "create: $component must leave Latest alone" >&2
        exit 1
    }
done
touch "$tmp/exists"
NOTES_LEN=10 create moq-ffi
grep -qx -- '--latest=false' "$tmp/edit-args" || {
    echo "edit: component release must leave Latest alone" >&2
    exit 1
}

for binary in moq-cli moq-relay; do
    rm -f "$tmp/exists" "$tmp/args"
    NOTES_LEN=10 create "$binary"
    if grep -qx -- '--latest=false' "$tmp/args"; then
        echo "create: $binary must be eligible for Latest" >&2
        exit 1
    fi
done

rm -f "$tmp/exists"
NOTES_LEN=125001 create
want="**Full Changelog**: https://github.com/moq-dev/moq/compare/moq-cli-v0.14.20...moq-cli-v0.22.0"
[[ "$(cat "$tmp/notes")" == "$want" ]] || {
    echo "create: overlong notes not replaced by the compare link" >&2
    exit 1
}

rm -f "$tmp/exists"
if NOTES_LEN=10 CREATE_FAILS=1 create; then
    echo "create: a failed create with no release passed" >&2
    exit 1
fi
PATH="$tmp/bin:$PATH" FAKE="$tmp" NOTES_LEN=10 CREATE_FAILS=1 GITHUB_REPOSITORY=moq-dev/moq RELEASE_TAG=moq-cli-v0.22.0 \
    RELEASE_TITLE="moq-cli v0.22.0" "$release" create "$tmp/artifacts" 2>"$tmp/err" >/dev/null || true
grep -q "no other job created moq-cli-v0.22.0" "$tmp/err" || {
    echo "create: a failed create did not name its cause" >&2
    exit 1
}

echo "release.sh create: ok"
