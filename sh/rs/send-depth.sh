#!/usr/bin/env bash
# Prove the session driver Send, its Sync check settled, moq-tokio's spawned
# session future Send, and native downstream futures Send at the default
# recursion limit on the flake's pinned nightly, so only a pin bump changes the
# compiler it checks. `async` is off by default, and without it the lib has no
# driver and the `send` test compiles to nothing.
#
# Usage: sh/rs/send-depth.sh [CRATE...]
#   Names pick the crates to prove, all of them by default.
set -euo pipefail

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
# Root the toolchain so a store collection cannot delete it between runs.
# mbx may have evicted the directory a `target` symlink points to, so create that.
mkdir -p "$(readlink -m "${CARGO_TARGET_DIR:-$PWD/target}")"
send_sysroot=$(nix build --out-link "${CARGO_TARGET_DIR:-$PWD/target}/nix-rust-nightly" --print-out-paths .#rust-nightly)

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
# Nightly shares no artifacts with stable target/; isolate its target dir so it
# never thrashes stable build fingerprints.
target_dir="${CARGO_TARGET_DIR:-$PWD/target}/send-depth"
check() {
    cargo check --locked --target-dir "$target_dir" "$@"
}
for crate in "${crates[@]}"; do
    case "$crate" in
        moq-net)
            check -p moq-net --features async --lib --test send
            check -p moq-net --no-default-features --features async --lib --test send
            ;;
        # It spawns the session future, which must prove Send at the same limit.
        moq-tokio) check -p moq-tokio --lib ;;
        # The relay spawns cluster dials and accepted sessions, which nest the deepest futures.
        moq-relay) check -p moq-relay --lib ;;
        # HLS spawns include followers with async alone and path followers with the default server.
        moq-hls)
            check -p moq-hls --lib --no-default-features --features async
            check -p moq-hls --lib
            ;;
        # These spawn or export nested async work whose Send proofs must remain shallow.
        moq-watch | moq-ffi | moq-audio) check -p "$crate" --lib --tests ;;
        *)
            echo "error: $crate has no Send proof" >&2
            exit 1
            ;;
    esac
done
