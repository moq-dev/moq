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
# Cargo must see the same translator as fetch. Track the tools, since unrelated
# PATH entries (such as .direnv/bin) differ between otherwise identical worktrees.
RATTLE_HARNESS_SNEK=$(realpath "$(type -P snek)")
# Snek uses git ls-files to check the MIR source ledger.
RATTLE_HARNESS_GIT=$(realpath "$(type -P git)")
export RATTLE_HARNESS_SNEK RATTLE_HARNESS_GIT
if [[ "${SNEK_ALLOW_MATERIALIZED:-}" == 1 ]]; then
    # Preserve the applet name when sha256sum is a symlink to coreutils.
    RATTLE_HARNESS_SHA256SUM=$(type -P sha256sum)
    export RATTLE_HARNESS_SHA256SUM
fi
"$RATTLE_HARNESS_SNEK" fetch "${crates[@]}"

# Select one member at a time so each harness keeps its own dependency features.
# The Rattle workspace doesn't use the root's .config/nextest.toml profiles.
cargo_in() {
    local crate=$1
    shift
    env -u NEXTEST_PROFILE cargo "$@" --locked --manifest-path "rattle/$crate/Cargo.toml" \
        --target-dir "target/rattle${mode:+-$mode}"
}

# shellcheck source-path=SCRIPTDIR source=workers.sh
source sh/workers.sh
workers=$(moq_workers)
logs=$(mktemp -d)
declare -A running=()
failed=()
cleanup() {
    local pid label
    # The job table also covers a signal between fork and recording $!.
    for pid in $(jobs -pr); do kill -TERM -- "-$pid" 2>/dev/null || true; done
    until wait; do :; done
    # Keep the last test and any slow-test diagnostics on cancellation.
    for label in "${running[@]}"; do
        echo "==> $label" >&2
        cat "$logs/$label" >&2
    done
    rm -rf "$logs"
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

reap() {
    local pid label status=0
    wait -n -p pid "${!running[@]}" || status=$?
    label=${running[$pid]}
    unset "running[$pid]"
    echo "==> $label"
    cat "$logs/$label"
    ((status == 0)) || failed+=("$label")
}
start() {
    local label="$1 $2"
    shift
    if ((${#running[@]} == slots)); then reap; fi
    # Give each job a process group so cancellation reaches its tests.
    set -m
    cargo_in "$@" </dev/null >"$logs/$label" 2>&1 &
    running[$!]=$label
}
finish() {
    while ((${#running[@]})); do reap; done
    set +m
    if ((${#failed[@]})); then
        printf 'error: rattle failed: %s\n' "${failed[@]}" >&2
        exit 1
    fi
}

if [[ "$mode" != miri ]]; then
    # Cargo locks each profile separately. Overlap the two builds, or a build and
    # tests. A single moq_host rustc peaks at 4.5 GiB on arm64. Two leave
    # room on a 16 GiB runner for Cargo, other dependencies and links.
    jobs=$(moq_cargo_jobs)
    ((jobs <= workers)) || jobs=$workers
    tests=${NEXTEST_TEST_THREADS:-num-cpus}
    if [[ "$tests" == num-cpus ]]; then tests=$workers; fi
    if [[ "$tests" =~ ^-[1-9][0-9]*$ ]]; then
        tests=$((workers + tests))
        ((tests > 0)) || tests=1
    fi
    if [[ ! "$tests" =~ ^[1-9][0-9]*$ ]]; then
        echo "error: expected a nonzero NEXTEST_TEST_THREADS or num-cpus" >&2
        exit 2
    fi
    ((tests <= workers)) || tests=$workers
    slots=2
    if ((jobs == 1 || tests == 1)); then slots=1; fi
    export CARGO_BUILD_JOBS=$((jobs / slots)) NEXTEST_TEST_THREADS=$((tests / slots))
fi

if [[ -z "$mode" ]]; then
    for crate in "${crates[@]}"; do
        start debug "$crate" nextest run
        start release "$crate" nextest run --release
    done
    finish
    export CARGO_BUILD_JOBS=$jobs NEXTEST_TEST_THREADS=$tests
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
    export RUSTFLAGS="${RUSTFLAGS:+$RUSTFLAGS }-Zsanitizer=address" ASAN_OPTIONS=detect_leaks=1
    for crate in "${crates[@]}"; do start asan "$crate" nextest run --target "$host"; done
    finish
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
# Its share of the host's workers, not of the queue's NEXTEST_TEST_THREADS, which is for tests that start threads.
slots=${#crates[@]}
threads=$((workers / slots))
export NEXTEST_TEST_THREADS=$((threads > 1 ? threads : 1))
for crate in "${crates[@]}"; do start miri "$crate" miri nextest run --no-fail-fast; done
finish
