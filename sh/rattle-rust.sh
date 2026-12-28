#!/usr/bin/env bash
# Test what Rattle's proofs don't cover: sh/rattle-rust.sh [asan|miri]
#
# - The Rust that `snek` makes of rattle/parity, and so of every crate there, answers what Rattle's interpreter
#   answered, in debug and in release, and slab_store and rangemap also from safe Rust.
# - The Rust that ships, in rs/kixel-net and rs/moq-net, answers the same as the port of it.
#
# `asan` runs the first under AddressSanitizer with its leak check instead, and `miri` some of its cases under Miri. They
# need a nightly toolchain with miri and rust-src, and Weekly runs them.
set -euo pipefail

cd "$(dirname "${BASH_SOURCE[0]}")/.."
mode=${1:-}
case "$mode" in
    "" | asan | miri) ;;
    *)
        echo "usage: $0 [asan|miri]" >&2
        exit 2
        ;;
esac

snek fetch parity
# rattle/parity is a workspace of its own, without the profiles of the root's .config/nextest.toml.
separate() { env -u NEXTEST_PROFILE cargo "$@"; }
translated=(--locked --manifest-path rattle/parity/Cargo.toml --target-dir "target/rattle${mode:+-$mode}")

if [[ -z "$mode" ]]; then
    separate nextest run "${translated[@]}"
    separate nextest run "${translated[@]}" --release
    cargo nextest run --locked -p kixel-net -p moq-net --lib -E 'test(/::parity::[a-z]+_agree$/)'
    exit
fi

COMPONENTS=miri,rust-src source sh/rs/nightly.sh
if [[ "$mode" == miri ]]; then
    if ! cargo miri --version >/dev/null 2>&1; then
        echo "rattle: Miri is missing: rustup component add --toolchain nightly miri rust-src" >&2
        exit 1
    fi
    # A process each, since Miri runs the threads of one in turn.
    separate miri nextest run "${translated[@]}"
else
    host=$(rustc -vV | sed -n 's/^host: //p')
    RUSTFLAGS="${RUSTFLAGS:+$RUSTFLAGS }-Zsanitizer=address" ASAN_OPTIONS=detect_leaks=1 \
        separate nextest run "${translated[@]}" --target "$host"
fi
