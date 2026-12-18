#!/usr/bin/env bash
set -euo pipefail

# Link-test a packaged moq.dev/moq-ffi on this host the way a consumer gets it.
# Its modules are served from a local GOPROXY, then a consumer's tidy go.sum
# must build a binary that calls into Rust while downloading only this
# platform's lib module, and `go mod vendor` must build and run too.
#
# A cgo library compiles without linking anything, so only a linked binary
# catches a missing system library in a lib module's LDFLAGS; the release runs
# this on each platform it ships before publishing.
#
# Usage: sh/go/link-test.sh PACKAGE
#
#   PACKAGE  package-ffi.sh's output, the moq-ffi-<version>-go directory or
#            its .tar.gz

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
PACKAGE="${1:?usage: link-test.sh PACKAGE}"

WORK=$(mktemp -d)
# Native Windows paths (C:/...), which both Git Bash and the go command read.
command -v cygpath >/dev/null 2>&1 && WORK=$(cygpath -m "$WORK")
trap 'chmod -R u+w "$WORK"; rm -rf "$WORK"' EXIT

if [[ -f "$PACKAGE" ]]; then
    tar -xzf "$PACKAGE" -C "$WORK"
    PACKAGE="$WORK/$(basename "$PACKAGE" .tar.gz)"
fi
PACKAGE="$(cd "$PACKAGE" && pwd)"
name=$(basename "$PACKAGE")
VERSION="${name#moq-ffi-}"
VERSION="v${VERSION%-go}"
HOST="$(go env GOOS)_$(go env GOARCH)"

# Build the proxy before pointing the go command at it: modzip's own
# dependencies come from the default proxy.
for dir in "$PACKAGE" "$PACKAGE"/lib/*/; do
    GOWORK=off go -C "$SCRIPT_DIR/modzip" run . \
        -dir "${dir%/}" -version "$VERSION" -time 2026-01-01T00:00:00Z -out "$WORK/proxy" >/dev/null
done

proxy="$WORK/proxy"
# The go command wants file:///C:/... on Windows.
[[ "$proxy" == /* ]] || proxy="/$proxy"
export GOPROXY="file://$proxy" GOSUMDB=off GOWORK=off GOTOOLCHAIN=local GOFLAGS=-modcacherw CGO_ENABLED=1

mkdir "$WORK/consumer"
cd "$WORK/consumer"
cat >go.mod <<EOF
module example.com/consumer

go 1.21

require moq.dev/moq-ffi $VERSION
EOF
# The generated package's init checks each scaffolding checksum against Rust's,
# so running the binary at all proves it called into the static library.
cat >main.go <<'EOF'
package main

import (
	"fmt"

	_ "moq.dev/moq-ffi/moq"
)

func main() { fmt.Println("moq-ffi linked") }
EOF

# Module commands ignore build tags, so tidy fetches every platform's lib.
GOMODCACHE="$WORK/tidy-cache" go mod tidy

# A build from the tidy go.sum, though, downloads only the host's.
export GOMODCACHE="$WORK/build-cache"
exe="consumer$(go env GOEXE)"
go build -o "$exe" .
"./$exe"
libs="$GOMODCACHE/cache/download/moq.dev/moq-ffi/lib"
fetched=$(find "$libs" -name '*.zip' 2>/dev/null | sed "s|^$libs/||; s|/@v/.*||" | sort)
if [[ "$fetched" != "$HOST" ]]; then
    echo "Error: building on $HOST downloaded these lib modules:" >&2
    printf '  %s\n' "$fetched" >&2
    exit 1
fi
echo "go build: downloaded only lib/$HOST"

go mod vendor
rm -f "$exe"
go build -mod=vendor -o "$exe" .
"./$exe"
echo "go mod vendor: built and ran"
