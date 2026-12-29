#!/usr/bin/env bash
set -euo pipefail

if [[ "${GITHUB_ACTIONS:-}" != true && "${LOCAL_SUPERVISED:-}" != 1 ]]; then
    exec bash "$(dirname "$0")/../local.sh" bash "$0" "$@"
fi

# Local smoke check for the Go module.
#
# Fails on in-tree Go that `gofmt -l` flags, then stages the ffi + wrapper
# modules from this checkout (sh/go/stage.sh), runs `go vet` and
# `go test -race` against them, and builds the interop client. Intended for `just go check`.
#
# The main repo stays binary-free: no `.a` or generated `.go` files land
# in go/ during local development. Everything happens in dist/, which is
# already gitignored at the repo root.
#
# Skipped cleanly on hosts without `go`, `cargo`, or `uniffi-bindgen-go`.

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
GO_DIR="$(cd "$SCRIPT_DIR/../../go" && pwd)"
WORKSPACE_DIR="$(cd "$GO_DIR/.." && pwd)"

if ! command -v go >/dev/null 2>&1; then
    echo "go check: no go on PATH, skipping" >&2
    exit 0
fi

# Formatting needs only go, so it runs before the cargo/uniffi skips below.
echo "go check: gofmt -l..."
UNFORMATTED=$(gofmt -l "$GO_DIR" "$SCRIPT_DIR")
if [[ -n "$UNFORMATTED" ]]; then
    echo "go check: gofmt found unformatted files (run gofmt -w on them):" >&2
    printf '%s\n' "$UNFORMATTED" >&2
    exit 1
fi

# The release's module zip tool needs only go too.
echo "go check: go vet modzip..."
(cd "$SCRIPT_DIR/modzip" && GOWORK=off go vet ./...)

if ! command -v cargo >/dev/null 2>&1; then
    echo "go check: no cargo on PATH, skipping" >&2
    exit 0
fi
if ! command -v uniffi-bindgen-go >/dev/null 2>&1; then
    echo "go check: uniffi-bindgen-go not on PATH, skipping" >&2
    echo "  install: cargo install uniffi-bindgen-go --git https://github.com/kixelated/uniffi-bindgen-go --rev v0.10.0-kixelated.3+v0.32.0 --locked" >&2
    exit 0
fi

# Give a local check its own stage so it can remove the entire tree without
# touching modules staged by other commands. Keep only the latest failure.
STAGE_PARENT="$WORKSPACE_DIR/dist"
if [[ "${GITHUB_ACTIONS:-}" != true ]]; then
    STAGE_PARENT="$STAGE_PARENT/go-check"
    rm -rf "$STAGE_PARENT"
    echo "go check: staging in $STAGE_PARENT"
fi
STAGED=$(bash "$SCRIPT_DIR/stage.sh" --output "$STAGE_PARENT")
FFI_PKG=$(printf '%s\n' "$STAGED" | sed -n 1p)
WRAPPER_PKG=$(printf '%s\n' "$STAGED" | sed -n 2p)

echo "go check: checking error sentinels..."
bash "$SCRIPT_DIR/check-errors.sh" \
    "$STAGE_PARENT/go-bindings/moq/moq.go" \
    "$GO_DIR/wrapper/errors.go" \
    "$GO_DIR/wrapper/errors_test.go"

# Keep extracted samples in the staged module so they compile against this
# checkout without becoming part of the published wrapper.
mkdir -p "$WRAPPER_PKG/docs"
cp "$SCRIPT_DIR/doc_prelude.go" "$WRAPPER_PKG/docs/prelude.go"
bash "$WORKSPACE_DIR/doc/lib/samples.sh" go \
    "$WORKSPACE_DIR/doc/lib/go/"*.md "$GO_DIR/wrapper/README.md" \
    >"$WRAPPER_PKG/docs/samples.go"

cd "$WRAPPER_PKG"
export CGO_ENABLED=1 GOFLAGS=-mod=mod
# vet type-checks every package, docs/ included, with its full analyzer set
# (`go test` runs only a subset), and `go test -race` builds and links every
# package with tests against the same CGo library. A separate `go build` would
# add only a link of docs/'s samples, which call the API vet already checked.
echo "go check: go vet ./..."
go vet ./...
# Uncached: Go's test cache does not key on the linked libmoq_ffi.a, so a change only to Rust would
# replay the last pass.
echo "go check: go test -race -count=1 ./..."
go test -race -count=1 ./...
# Only the interop runs start this client, so a binding change that breaks it must fail here.
echo "go check: building the interop client..."
bash "$WORKSPACE_DIR/test/interop/clients/go/build.sh" "$FFI_PKG" "$WRAPPER_PKG" \
    "$STAGE_PARENT/go-interop" "$STAGE_PARENT/go-interop/interop"
if [[ "${GITHUB_ACTIONS:-}" != true ]]; then
    cd "$WORKSPACE_DIR"
    rm -rf "$STAGE_PARENT"
fi
echo "go check: ok"
