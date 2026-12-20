#!/usr/bin/env bash
set -euo pipefail
# shellcheck source-path=SCRIPTDIR source=../../sh/jq.sh
source "$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)/../../sh/jq.sh"

# Download versions of moq.dev/moq-ffi, and the lib/<goos>_<goarch> modules
# each requires, through a module proxy from a clean module cache, so the go
# command checks each against sum.golang.org, and print their go.sum lines.
#
# Usage: infra/go/verify.sh [--proxy URL] [VERSION...]
#
#   --proxy URL  GOPROXY to read through, default https://go.moq.dev. `direct`
#                follows moq.dev's vanity tag, as `GOPROXY=direct` users do.
#
# Without versions, it checks every version the proxy lists, and fails if the
# proxy lacks any version proxy.golang.org lists.

MODULE=moq.dev/moq-ffi
PROXY=https://go.moq.dev
VERSIONS=()
while [[ $# -gt 0 ]]; do
    case $1 in
        --proxy)
            PROXY="$2"
            shift 2
            ;;
        -h | --help)
            grep '^#' "$0" | sed 's/^# \{0,1\}//'
            exit 0
            ;;
        -*)
            echo "Unknown option: $1" >&2
            exit 1
            ;;
        *)
            VERSIONS+=("$1")
            shift
            ;;
    esac
done

WORK=$(mktemp -d)
trap 'chmod -R u+w "$WORK"; rm -rf "$WORK"' EXIT
export GOMODCACHE="$WORK/mod" GOFLAGS=-modcacherw GOWORK=off
export GOPROXY="$PROXY" GOSUMDB=sum.golang.org GONOSUMDB='' GONOPROXY='' GOPRIVATE='' GOINSECURE=''

if [[ "${#VERSIONS[@]}" -eq 0 ]]; then
    served=$(go list -m -versions -json "$MODULE" | jq --binary -r '.Versions[]?')
    expected=$(curl -fsSL "https://proxy.golang.org/$MODULE/@v/list")
    missing=$(grep -vxF -f <(printf '%s\n' "$served") <<<"$expected" || true)
    if [[ -n "$missing" ]]; then
        echo "Error: $PROXY lacks versions proxy.golang.org lists:" >&2
        printf '  %s\n' "$missing" >&2
        exit 1
    fi
    # A read loop, not mapfile: macOS ships bash 3.2.
    while IFS= read -r v; do VERSIONS+=("$v"); done <<<"$served"
fi

for v in "${VERSIONS[@]}"; do
    gomod=$(go mod download -json "$MODULE@$v" | tee "$WORK/download.json" | jq --binary -r .GoMod)
    # Versions before the split into per-platform modules require none.
    libs=$(go mod edit -json "$gomod" | jq --binary -r --arg prefix "$MODULE/lib/" \
        '.Require[]? | select(.Path | startswith($prefix)) | "\(.Path)@\(.Version)"')
    # shellcheck disable=SC2086 # one argument per lib module
    [[ -z "$libs" ]] || go mod download -json $libs >>"$WORK/download.json"
    jq --binary -r '"\(.Path) \(.Version) \(.Sum)"' "$WORK/download.json"
    chmod -R u+w "$GOMODCACHE"
    rm -rf "${GOMODCACHE:?}/$MODULE@$v" "${GOMODCACHE:?}/$MODULE/lib" "$GOMODCACHE/cache/download/$MODULE"
done
