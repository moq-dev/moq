#!/usr/bin/env bash
set -euo pipefail

if [[ "${GITHUB_ACTIONS:-}" != true && "${LOCAL_SUPERVISED:-}" != 1 ]]; then
    exec bash "$(dirname "$0")/../local.sh" bash "$0" "$@"
fi

# Even the full matrix must keep this library build free of dev-dependencies.
if [[ $# != 0 && ! ($# == 1 && $1 == --all) ]]; then
    echo 'usage: just rs net-features [--all]' >&2
    exit 2
fi

# Build kixel-net and moq-net alone: a workspace build unifies default features back in.
# Normal dependencies exclude the simulation executor and bench-only Tokio.
for crate in kixel-net moq-net; do
    minimal=$(cargo tree --locked -p "$crate" --no-default-features -e normal --prefix none)
    if grep -qE '^tokio ' <<<"$minimal"; then
        echo "$crate without async must not depend on a native runtime" >&2
        exit 1
    fi

    # Tests build dev-dependencies too. Reject any path that enables async before
    # compiling them, so a green test run cannot hide a broken minimal build.
    features=$(cargo tree --locked -p "$crate" --no-default-features -e features -i "$crate")
    if grep -qE "$crate feature \"(async|default|_fuzz)\"" <<<"$features"; then
        echo "$crate test dependencies must not enable async" >&2
        echo "$features" >&2
        exit 1
    fi
done

# shellcheck source=sh/checks.sh
source "$(dirname "${BASH_SOURCE[0]}")/../checks.sh"

for crate in kixel-net moq-net; do
    run cargo clippy --locked -p "$crate" --no-default-features --lib -- -D warnings
    run env RUSTDOCFLAGS="-D warnings" cargo doc --locked -p "$crate" --no-default-features --no-deps
    run bash sh/rs/nextest.sh cargo nextest run --locked -p "$crate" --no-default-features --tests
done
finish
