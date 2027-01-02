#!/usr/bin/env bash
# Test what Rattle's proofs don't cover: sh/rattle-rust.sh [asan | [miri] [--list] [CRATE...]]
#
# - The Rust that `snek` makes of rattle/parity and each rattle/*_cases, and so of every crate there, answers what Rattle's
#   interpreter answered, in debug and in release, and slab_store, rangemap, the live rings and the group cache also from
#   safe Rust. rattle/lite07_cases is also a relay between endpoints of rs/moq-net, on every version of moq-lite that ships.
# - rattle/moq_host brings tracks from node to node over every version of moq-lite and moq-transport and over kixel-00, also while sessions end and streams come in
#   any order, and gives back all that it held.
# - The Rust that ships, in rs/kixel-net and rs/moq-net, answers the same as the port of it.
#
# `asan` runs the first under AddressSanitizer with its leak check instead, on a nightly toolchain with rust-src, in
# Weekly. `miri` runs some of its cases under Miri, on the flake's pinned nightly, or on hosts without Nix a rustup nightly
# with miri and rust-src. Each CRATE under rattle/ narrows it to the harnesses that reach one of them, as `just ci` does
# for a diff; Weekly runs them all. `--list` prints those harnesses instead.
set -euo pipefail

cd "${BASH_SOURCE[0]%/*}/.."
usage() {
    echo "usage: $0 [asan | [miri] [--list] [CRATE...]]" >&2
    exit 2
}
mode=
case "${1:-}" in
    asan | miri)
        mode=$1
        shift
        [[ "$mode" != asan || $# == 0 ]] || usage
        ;;
esac
list=
if [[ "${1:-}" == --list ]]; then
    list=1
    shift
fi

crates=(parity live_cases cache_cases route_cases bridge_cases ietf_cases lite07_cases lite08_cases moq_host)
if (($#)); then
    # Each harness whose snek.toml `deps` lead to a named crate, or that is one.
    reached=$(python3 - "$@" -- "${crates[@]}" <<'EOF'
import sys
import tomllib
from pathlib import Path

split = sys.argv.index("--")
named, harnesses = set(sys.argv[1:split]), sys.argv[split + 1 :]
manifests = {path.parent.name: path for path in Path("rattle").glob("*/snek.toml")}
if unknown := sorted(named - manifests.keys()):
    sys.exit(f"rattle: no such crate under rattle/: {' '.join(unknown)}")


def reaches(crate, seen):
    if crate not in seen:
        seen.add(crate)
        for dep in tomllib.loads(manifests[crate].read_text()).get("deps", []):
            reaches(dep, seen)
    return seen


print(*(harness for harness in harnesses if reaches(harness, set()) & named))
EOF
    )
    read -ra crates <<<"$reached"
fi
if [[ -n "$list" ]]; then
    ((${#crates[@]} == 0)) || printf '%s\n' "${crates[@]}"
    exit
fi
if ((${#crates[@]} == 0)); then
    echo "rattle: no harness reaches $*"
    exit
fi
snek fetch "${crates[@]}"
# Runs Cargo in one crate. They are workspaces of their own, without the profiles of the root's .config/nextest.toml.
cargo_in() {
    local crate=$1
    shift
    env -u NEXTEST_PROFILE cargo "$@" --locked --manifest-path "rattle/$crate/Cargo.toml" \
        --target-dir "target/rattle${mode:+-$mode}"
}
translated() {
    for crate in "${crates[@]}"; do cargo_in "$crate" "$@"; done
}

if [[ -z "$mode" ]]; then
    translated nextest run
    translated nextest run --release
    # Each benchmark once, which checks what its readers got. `rattle/README.md` says how to count or time them.
    if [[ " ${crates[*]} " == *" live_cases "* ]]; then
        cargo_in live_cases bench
    fi
    if [[ " ${crates[*]} " == *" parity "* ]]; then
        cargo nextest run --locked -p kixel-net -p moq-net --lib -E 'test(/::parity::[a-z]+_agree$/)'
    fi
    exit
fi

if [[ "$mode" == asan ]]; then
    COMPONENTS=miri,rust-src source sh/rs/nightly.sh
    host=$(rustc -vV | sed -n 's/^host: //p')
    RUSTFLAGS="${RUSTFLAGS:+$RUSTFLAGS }-Zsanitizer=address" ASAN_OPTIONS=detect_leaks=1 \
        translated nextest run --target "$host"
    exit
fi

if command -v nix >/dev/null 2>&1; then
    # The nightly flake.nix pins, so that only a bump of it changes the Miri that gates a merge.
    # Rooted so a store collection cannot delete it; mbx may have evicted what a `target` symlink points to.
    mkdir -p "$(readlink -m target)"
    link=target/nix-rust-miri
    pin=$(git hash-object flake.nix flake.lock)
    sysroot=$(readlink "$link" || true)
    if [[ ! -x "$link/bin/cargo-miri" || "$(cat "$link.stamp" 2>/dev/null)" != "$pin"$'\n'"$sysroot" ]]; then
        sysroot=$(nix build --out-link "$link" --print-out-paths .#rust-miri)
        printf '%s\n' "$pin" "$sysroot" >"$link.stamp.$$"
        mv -f "$link.stamp.$$" "$link.stamp"
    fi
    export PATH="$sysroot/bin:$PATH"
else
    COMPONENTS=miri,rust-src source sh/rs/nightly.sh
fi
if ! cargo miri --version; then
    echo "rattle: Miri is missing: rustup component add --toolchain nightly miri rust-src" >&2
    exit 1
fi
cargo miri setup

# The harnesses run at once, since a few long tests take most of the time of each. Cargo builds them in turn, as they
# share a target directory. nextest gives each test a process, since Miri runs the threads of one in turn.
# shellcheck source-path=SCRIPTDIR source=workers.sh
source sh/workers.sh
# Its share of the host's workers, not of the queue's NEXTEST_TEST_THREADS, which is for tests that start threads.
threads=$(($(moq_workers) / ${#crates[@]}))
export NEXTEST_TEST_THREADS=$((threads > 1 ? threads : 1))
logs=$(mktemp -d)
declare -A running=()
cleanup() {
    local pid
    for pid in "${!running[@]}"; do kill -TERM -- "-$pid" 2>/dev/null || true; done
    until wait; do :; done
    rm -rf "$logs"
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM
# A process group each, so a cancel reaches every test.
set -m
for crate in "${crates[@]}"; do
    cargo_in "$crate" miri nextest run --no-fail-fast </dev/null >"$logs/$crate" 2>&1 &
    running[$!]=$crate
done
failed=()
while ((${#running[@]})); do
    status=0
    wait -n -p pid "${!running[@]}" || status=$?
    crate=${running[$pid]}
    unset "running[$pid]"
    echo "==> miri $crate"
    cat "$logs/$crate"
    ((status == 0)) || failed+=("$crate")
done
if ((${#failed[@]})); then
    echo "error: Miri failed: ${failed[*]}" >&2
    exit 1
fi
