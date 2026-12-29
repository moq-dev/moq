#!/usr/bin/env bash
# Test what Rattle's proofs don't cover: sh/rattle-rust.sh [asan|miri]
#
# - The Rust that `snek` makes of rattle/parity and each rattle/*_cases, and so of every crate there, answers what Rattle's
#   interpreter answered, in debug and in release, and slab_store, rangemap, the live rings and the group cache also from
#   safe Rust. rattle/lite07_cases is also a relay between endpoints of rs/moq-net, on every version of moq-lite that ships.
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

crates=(parity live_cases cache_cases route_cases bridge_cases ietf_cases lite07_cases lite08_cases)
snek fetch "${crates[@]}"
# Runs Cargo in each crate. They are workspaces of their own, without the profiles of the root's .config/nextest.toml.
translated() {
    for crate in "${crates[@]}"; do
        env -u NEXTEST_PROFILE cargo "$@" --locked --manifest-path "rattle/$crate/Cargo.toml" \
            --target-dir "target/rattle${mode:+-$mode}"
    done
}

if [[ -z "$mode" ]]; then
    translated nextest run
    translated nextest run --release
    # Each benchmark once, which checks what its readers got. `rattle/README.md` says how to count or time them.
    env -u NEXTEST_PROFILE cargo bench --locked --manifest-path rattle/live_cases/Cargo.toml --target-dir target/rattle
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
    translated miri nextest run
else
    host=$(rustc -vV | sed -n 's/^host: //p')
    RUSTFLAGS="${RUSTFLAGS:+$RUSTFLAGS }-Zsanitizer=address" ASAN_OPTIONS=detect_leaks=1 \
        translated nextest run --target "$host"
fi
