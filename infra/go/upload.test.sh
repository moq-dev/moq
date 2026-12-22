#!/usr/bin/env bash
set -euo pipefail

# Exercises upload.sh against a local directory standing in for the bucket, via
# GO_BUCKET. The case worth a test: an upload interrupted after a lib module but
# before its parent must not leave that lib version listed after a later
# release rewrites the lists, since its required parent version is unserved.

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"

command -v rclone >/dev/null 2>&1 || {
    echo "upload test: no rclone on PATH; run it in the dev shell" >&2
    exit 1
}

WORK=$(mktemp -d)
trap 'rm -rf "$WORK"' EXIT
export GO_BUCKET="$WORK/bucket"
# No host remotes, and no notice about the missing config file.
touch "$WORK/rclone.conf"
export RCLONE_CONFIG="$WORK/rclone.conf"

PARENT=moq.dev/moq-ffi
LIB=moq.dev/moq-ffi/lib/linux_amd64

# stage <dir> <module> <version>: one version's GOPROXY files.
stage() {
    mkdir -p "$1/$2/@v"
    for ext in info mod zip; do
        echo "$2 $3 $ext" >"$1/$2/@v/$3.$ext"
    done
}

# An interrupted v1.0.0: only the lib reached the bucket, unlisted.
stage "$WORK/bucket" "$LIB" v1.0.0

# A complete v1.0.1 release rewrites every list.
stage "$WORK/rel" "$PARENT" v1.0.1
stage "$WORK/rel" "$LIB" v1.0.1
"$HERE/upload.sh" "$WORK/rel" >/dev/null

FAILED=0
# expect <module> <expected list>
expect() {
    local actual
    actual=$(cat "$GO_BUCKET/$1/@v/list")
    if [[ "$actual" == "$2" ]]; then
        echo "  ok: $1 lists $(tr '\n' ' ' <<<"$2")"
    else
        echo "  FAIL: $1 lists '$actual', expected '$2'" >&2
        FAILED=1
    fi
}

expect "$PARENT" v1.0.1
expect "$LIB" v1.0.1

# Finishing v1.0.0 lists it in both.
rm -rf "$WORK/rel"
stage "$WORK/rel" "$PARENT" v1.0.0
stage "$WORK/rel" "$LIB" v1.0.0
"$HERE/upload.sh" "$WORK/rel" >/dev/null
expect "$PARENT" $'v1.0.0\nv1.0.1'
expect "$LIB" $'v1.0.0\nv1.0.1'

exit "$FAILED"
