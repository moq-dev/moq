#!/usr/bin/env bash
# Prove the session driver Send, its Sync check settled, moq-tokio's spawned
# session future Send, and native downstream futures Send at the default
# recursion limit on the flake's pinned nightly, so only a pin bump changes the
# compiler it checks.
#
# Usage: sh/rs/send-depth.sh [CRATE...]
#   Names pick the crates to prove, all of them by default.
set -euo pipefail
# shellcheck source-path=SCRIPTDIR source=../workers.sh
source "$(dirname "$0")/../workers.sh"

cd "$(git rev-parse --show-toplevel)"

all=(moq-net moq-tokio moq-relay moq-hls moq-watch moq-ffi moq-audio)
crates=("$@")
((${#crates[@]})) || crates=("${all[@]}")
for crate in "${crates[@]}"; do
    if [[ " ${all[*]} " != *" $crate "* ]]; then
        echo "usage: sh/rs/send-depth.sh [CRATE...], from: ${all[*]}" >&2
        exit 2
    fi
done

# The pin lives only in flake.nix. A host without Nix, such as Windows, skips
# the check like any other missing tool (see sh/dispatch.sh); CI_STRICT, which
# every CI job sets, fails instead, since there a skip would read as a pass.
if ! command -v nix >/dev/null 2>&1; then
    if [[ -n "${CI_STRICT:-}" ]]; then
        echo "rs: send-depth needs nix for the pinned nightly" >&2
        exit 1
    fi
    echo "rs: nix is missing; skipping send-depth, which needs the flake's pinned nightly" >&2
    exit 0
fi
target="${CARGO_TARGET_DIR:-$PWD/target}"
# Root the toolchain so a store collection cannot delete it between runs.
# mbx may have evicted the directory a `target` symlink points to, so create that.
mkdir -p "$(readlink -m "$target")"
# Evaluating the flake takes seconds even when the toolchain is built, so reuse
# the link while the two files that pin it are unchanged. The stamp also names
# the store path, since sh/rs/fuzz.sh moves the same link without stamping it.
link="$target/nix-rust-nightly"
stamp="$target/nix-rust-nightly.stamp"
pin=$(git hash-object flake.nix flake.lock)
send_sysroot=$(readlink "$link" || true)
if [[ ! -x "$link/bin/rustc" || "$(cat "$stamp" 2>/dev/null)" != "$pin"$'\n'"$send_sysroot" ]]; then
    send_sysroot=$(nix build --out-link "$link" --print-out-paths .#rust-nightly)
    printf '%s\n' "$pin" "$send_sysroot" >"$stamp"
fi

# Nix puts its pinned stable compiler first; cargo and rustc must both be nightly.
export PATH="$send_sysroot/bin:$PATH"
# The nightly's cargo now shadows the Cargo shim `mbx setup` installs, as the
# dev shell's stable one does; put the shim back in front so the build stays
# cached. mbx runs the next cargo on PATH, the nightly's (see flake.nix).
mbx_shim=$( (mbx setup --status 2>/dev/null || true) | sed -n '1s/.*: //p')
if [[ -x "$mbx_shim" ]]; then
    PATH="${mbx_shim%/*}:$PATH"
fi
export RUSTC="$send_sysroot/bin/rustc"
export RUSTDOC="$send_sysroot/bin/rustdoc"
export RUSTFLAGS="${RUSTFLAGS:+$RUSTFLAGS }-D recursion_depth_exceeding_limit"
rustc --version
cargo --version

# One command per proof, since Cargo unifies features across the packages and
# targets one command selects: moq-relay turns on moq-tokio's `_kixel`, and
# `--tests` turns on `_test`, hiding the code that ships without them.
proofs=()
for crate in "${crates[@]}"; do
    case "$crate" in
        moq-net) proofs+=("moq-net -p moq-net --lib --test send") ;;
        # It spawns the session future, which must prove Send at the same limit.
        moq-tokio) proofs+=("moq-tokio -p moq-tokio --lib") ;;
        # The relay spawns cluster dials and accepted sessions, which nest the deepest futures.
        moq-relay) proofs+=("moq-relay -p moq-relay --lib") ;;
        # HLS spawns include followers without the server and path followers with it.
        moq-hls)
            proofs+=(
                "moq-hls-minimal -p moq-hls --lib --no-default-features"
                "moq-hls -p moq-hls --lib"
            )
            ;;
        # These spawn or export nested async work whose Send proofs must remain shallow.
        moq-watch | moq-ffi | moq-audio) proofs+=("$crate -p $crate --lib --tests") ;;
        *)
            echo "error: $crate has no Send proof" >&2
            exit 1
            ;;
    esac
done

# Cargo locks a target directory for a whole build, so each lane has its own. A
# small host gets one lane, and so one copy of the dependencies, as a hosted
# runner has little disk. Separate commands stay apart in a shared directory.
# Nightly shares no artifacts with stable target/, so none thrash its fingerprints.
# The proofs together start about as many compilers as one Cargo would.
cpus=$(nproc)
workers=$(moq_workers)
cargo_budget=$(moq_cargo_jobs)
if [[ "${GITHUB_ACTIONS:-}" == true || "${CHECK_DEDICATED_HOST:-}" == 1 ]]; then
    lanes=$((cpus / 4))
else
    lanes=$((workers / 4))
    ((lanes >= 1)) || lanes=1
    ((lanes <= 2)) || lanes=2
fi
((lanes >= 1)) || lanes=1
((lanes <= ${#proofs[@]})) || lanes=${#proofs[@]}
((lanes <= cargo_budget)) || lanes=$cargo_budget
jobs=$((cargo_budget / lanes))
((jobs >= 1)) || jobs=1

logs=$(mktemp -d)
declare -A running=() lane_of=()
free=()
for ((lane = lanes - 1; lane >= 0; lane--)); do free+=("$lane"); done
cleanup() {
    local pid
    for pid in "${!running[@]}"; do kill -TERM -- "-$pid" 2>/dev/null || true; done
    until wait; do :; done
    rm -rf "$logs"
    if [[ -n "${local_target:-}" ]]; then rm -rf "$local_target"; fi
}
local_target=
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM
# Keep the queue runner's warm lanes. Locally, each invocation owns its
# lanes until all its cargo jobs have exited, even on cancellation.
if [[ "${GITHUB_ACTIONS:-}" != true ]]; then
    local_target=$(mktemp -d "$target/send-depth.XXXXXX")
fi
target_dir=${local_target:-"$target/send-depth"}
# Each proof runs in its own process group, since the mbx shim exits on a TERM
# without passing it to its cargo.
set -m

failed=()
# Wait for one proof, then print its whole log so none interleave.
reap() {
    local pid key status=0
    wait -n -p pid "${!running[@]}" || status=$?
    key=${running[$pid]}
    free+=("${lane_of[$pid]}")
    unset "running[$pid]"
    echo "==> send-depth $key"
    cat "$logs/$key"
    ((status == 0)) || failed+=("$key")
}
for proof in "${proofs[@]}"; do
    ((${#free[@]})) || reap
    lane=${free[-1]}
    unset "free[-1]"
    read -ra args <<<"$proof"
    key=${args[0]}
    cargo check --locked -j "$jobs" --target-dir "$target_dir/$lane" "${args[@]:1}" </dev/null >"$logs/$key" 2>&1 &
    running[$!]=$key
    lane_of[$!]=$lane
done
while ((${#running[@]})); do reap; done

if ((${#failed[@]})); then
    echo "error: send-depth failed: ${failed[*]}" >&2
    exit 1
fi
