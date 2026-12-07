#!/usr/bin/env bash
# Run clippy for macOS and Windows from any host, so a platform-gated compile
# error or unfulfilled lint expectation fails the gate rather than the nightly
# native lanes. The selection comes from `sh/rs/select.sh cross`; the targets
# are the Mac runner's and the one release-binary.yml ships for Windows.
#
# moq-video, when selected, is also linted for iOS with `capture` on: its
# camera and screen backends are the only iOS-only code, and no lane builds
# them otherwise. Its library alone, since the tests' dev-dependencies build C
# that zig has no iOS headers for.
#
# Lints library, binary, and example targets only: test targets made up most of
# this check's CPU. The Nightly macOS and Windows lanes compile and run them
# natively, but never run clippy on them, so a lint in platform-gated test or
# bench code goes unchecked.
#
# Usage: sh/rs/cross-lint.sh [--lib] CARGO_ARGS...
#   Pass `--lib` when a selected crate has a library: cargo rejects it for a
#   selection of bin-only crates, so select.sh decides.
set -euo pipefail

cd "$(git rev-parse --show-toplevel)"

targets=(aarch64-apple-darwin x86_64-pc-windows-msvc)

# The dev shell's compiler plus those targets' std, pinned in flake.nix.
sysroot=$(nix build --no-link --print-out-paths .#rust-cross)
export PATH="$sysroot/bin:$PATH"
# Put the Cargo shim `mbx setup` installs back in front, as the dev shell
# does, so the build stays cached.
mbx_shim=$( (mbx setup --status 2>/dev/null || true) | sed -n '1s/.*: //p')
if [[ -x "$mbx_shim" ]]; then
    PATH="${mbx_shim%/*}:$PATH"
fi
export RUSTC="$sysroot/bin/rustc"

# A build script's C and C++ for a foreign target go through zig, which
# carries every target's libc headers. Put sh/rs on PATH and export bare names
# so the compiler environment does not embed $PWD and bust mbx across checkouts.
export PATH="$PATH:$PWD/sh/rs"
for target in "${targets[@]}"; do
    var=${target//-/_}
    export "CC_$var=zig-cc.sh" "CXX_$var=zig-c++.sh" "AR_$var=zig-ar.sh"
done

# Keep cross artifacts in their own target dir inside target/ so check rs_cross
# does not hold target/.cargo-lock while check rs runs in parallel.
target_dir="${CARGO_TARGET_DIR:-$PWD/target}/cross"

# Both targets in one build share its host build scripts and proc macros.
cargo clippy --locked --target-dir "$target_dir" "${targets[@]/#/--target=}" --bins --examples "$@" -- -D warnings

# A selection without `--package` is the whole workspace.
ios=true
for arg; do
    case "$arg" in
        --package) ios=false ;;
    esac
done
for arg; do
    case "$arg" in
        */rs/moq-video#*) ios=true ;;
    esac
done
if [[ "$ios" == true ]]; then
    cargo clippy --locked --target-dir "$target_dir" --target=aarch64-apple-ios --package moq-video --features capture --lib -- -D warnings
fi
