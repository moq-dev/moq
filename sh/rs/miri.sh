#!/usr/bin/env bash
# Run the hand-written in-memory unsafe under Miri: sh/rs/miri.sh [NEXTEST_ARGS...]
#
# Nightly only: Miri interprets every instruction, orders of magnitude slower than a
# native test, so the `miri` nextest profile gives each test longer. A test Miri cannot
# run (foreign calls, real sockets, the wall clock) carries
# `#[cfg_attr(miri, ignore = "...")]` rather than leaving a filter here.
set -euo pipefail

cd "$(git rev-parse --show-toplevel)"

COMPONENTS=miri,rust-src source sh/rs/nightly.sh
if ! cargo miri --version >/dev/null 2>&1; then
    echo "rs: Miri is missing: rustup component add --toolchain nightly miri rust-src" >&2
    exit 1
fi

cargo miri nextest run --locked --profile miri --no-fail-fast \
    -p kio -p kixel-net -p moq-net -p kuic-sock -p moq-uring --lib "$@"
