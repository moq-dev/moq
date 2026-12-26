#!/usr/bin/env bash
set -euo pipefail

# Build the Go client against the ffi and wrapper modules sh/go/stage.sh staged:
#
#   build.sh FFI_PKG WRAPPER_PKG SCRATCH OUTPUT
#
# It builds a copy in SCRATCH, so the committed go.mod keeps its placeholder require.
ffi_pkg=$1
wrapper_pkg=$2
scratch=$3
output=$4

mkdir -p "$scratch"
cp "$(dirname "${BASH_SOURCE[0]}")"/{go.mod,main.go} "$scratch/"
cd "$scratch"
export CGO_ENABLED=1 GOFLAGS=-mod=mod
replaces=(-replace="moq.dev/moq=$wrapper_pkg" -replace="moq.dev/moq-ffi=$ffi_pkg")
for lib in "$ffi_pkg"/lib/*/; do
    replaces+=(-replace="moq.dev/moq-ffi/lib/$(basename "$lib")=${lib%/}")
done
go mod edit "${replaces[@]}"
# The copy may lie outside the git tree, and stamping VCS info fails in a worktree.
go build -buildvcs=false -o "$output" .
