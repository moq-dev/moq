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
# `--wasm` instead proves the browser crates build for wasm32-wasip1 free of
# browser bindings and native I/O. Its serial builds share nothing with the
# gate's, so Nightly's Features runs it (`just rs wasm`), not the merge queue.
#
# `--lib-only` lints just the libraries, for iOS too, with the caller's packages
# and features on every target. Bins and examples pull in dev-dependencies, whose
# features would hide one the library forgot to enable. media-features.sh uses
# it to lint moq-video with one capture source at a time.
#
# Usage: sh/rs/cross-lint.sh --wasm [PACKAGE...]
#        sh/rs/cross-lint.sh --lib-only CARGO_ARGS...
#        sh/rs/cross-lint.sh [--lib] CARGO_ARGS...
#   Pass `--lib` when a selected crate has a library: cargo rejects it for a
#   selection of bin-only crates, so select.sh decides.
set -euo pipefail
# shellcheck source-path=SCRIPTDIR source=../workers.sh
source "$(dirname "$0")/../workers.sh"

cd "$(git rev-parse --show-toplevel)"

targets=(aarch64-apple-darwin x86_64-pc-windows-msvc)

# The dev shell's compiler plus those targets' std, pinned in flake.nix.
# Root the toolchain so a store collection cannot delete it between runs.
# mbx may have evicted the directory a `target` symlink points to, so create that.
target_root="${CARGO_TARGET_DIR:-$PWD/target}"
mkdir -p "$(readlink -m "$target_root")"
# Evaluating the flake takes seconds, so reuse the rooted toolchain while the
# flake is unchanged. The stamp names the store path too, so it never vouches
# for a link that another build replaced.
sysroot_link="$target_root/nix-rust-cross"
flake=$(git hash-object --no-filters flake.nix flake.lock)
sysroot=$(readlink "$sysroot_link" || true)
if [[ ! -x "$sysroot/bin/rustc" || "$(cat "$sysroot_link.stamp" 2>/dev/null)" != "$flake"$'\n'"$sysroot" ]]; then
    sysroot=$(nix build --out-link "$sysroot_link" --print-out-paths .#rust-cross)
    printf '%s\n' "$flake" "$sysroot" >"$sysroot_link.stamp"
fi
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

# Keep cross artifacts in their own target dir inside target/ so the foreign
# sysroot never thrashes host build fingerprints.
target_dir="$target_root/cross"

# mbx shares a proc macro's action across Cargo homes. Without path trimming,
# rebuilding just that macro changes its rustc hash and leaves cached target
# metadata referring to the old hash. See sh/rs/cross-cache.sh.
# Name the Nix sysroot so mbx can normalize Cargo's rust-src remap too.
export RUSTUP_HOME="$sysroot"
export CARGO_UNSTABLE_TRIM_PATHS=true CARGO_PROFILE_DEV_BUILD_OVERRIDE_TRIM_PATHS=all
# Only Cargo needs unstable options. Keep rustc and build scripts on stable.
export RUSTC_BOOTSTRAP=1
clippy_budget=$(moq_cargo_jobs)
clippy_jobs=$clippy_budget
clippy=(cargo clippy --config 'env.RUSTC_BOOTSTRAP.value="-1"' --config env.RUSTC_BOOTSTRAP.force=true --locked -j "$clippy_jobs")

if [[ "${1:-}" == --wasm ]]; then
    shift
    if (($# == 0)); then set -- qmux moq-stats moq-net hang moq-json moq-msf; fi
    # Select by path to disambiguate the older qmux used by interop tests.
    for package in "$@"; do
        args=(--target wasm32-wasip1 --manifest-path "rs/$package/Cargo.toml" --no-default-features)
        tree=$(cargo tree --locked "${args[@]}" -e normal --prefix none)
        if grep -E '^(wasm-bindgen|js-sys|web-sys|tokio|tokio-tungstenite|tokio-rustls|rustls-platform-verifier|reqwest|socket2|mio) ' <<<"$tree"; then
            echo "$package pulls browser bindings or native I/O on wasm32-wasip1" >&2
            exit 1
        fi
        "${clippy[@]}" --target-dir "$target_dir" "${args[@]}" --lib -- -D warnings
    done
    exit 0
fi

ios=true
if [[ "${1:-}" == --lib-only ]]; then
    shift
    lint=(--lib "$@")
    ios_lint=("${lint[@]}")
else
    lint=(--bins --examples "$@")
    ios_lint=(--package moq-video --features capture --lib)
    # A selection without `--package` is the whole workspace.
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
fi

# The iOS lint runs beside the others, in its own target dir since Cargo locks
# one for a whole build. Its output waits in a file so the two never interleave.
run_ios() {
    "${clippy[@]}" --target-dir "$target_dir-ios" --target=aarch64-apple-ios "${ios_lint[@]}" -- -D warnings
}

if [[ "$ios" == true ]]; then
    if [[ "${GITHUB_ACTIONS:-}" != true && "${CHECK_DEDICATED_HOST:-}" != 1 ]]; then
        clippy_jobs=$((clippy_jobs / 2))
    fi
    ((clippy_jobs >= 1)) || clippy_jobs=1
    clippy=(cargo clippy --config 'env.RUSTC_BOOTSTRAP.value="-1"' --config env.RUSTC_BOOTSTRAP.force=true --locked -j "$clippy_jobs")
fi

# Split the checkout budget between the two builds so their combined Cargo
# jobs stay within the caller's limit.
ios_pid=
ios_log=
ios_status=0
if [[ "$ios" == true && "$clippy_budget" -gt 1 ]]; then
    ios_log=$(mktemp)
    run_ios >"$ios_log" 2>&1 &
    ios_pid=$!
    trap 'kill "$ios_pid" 2>/dev/null || true; rm -f "$ios_log"' EXIT
elif [[ "$ios" == true ]]; then
    run_ios || ios_status=$?
fi

# Both targets in one build share its host build scripts and proc macros.
status=0
"${clippy[@]}" --target-dir "$target_dir" "${targets[@]/#/--target=}" "${lint[@]}" -- -D warnings || status=$?

if [[ "$ios" == true ]]; then
    if [[ -n "$ios_pid" ]]; then wait "$ios_pid" || ios_status=$?; fi
    if [[ -n "$ios_log" ]]; then cat "$ios_log" >&2; fi
    trap - EXIT
    rm -f "$ios_log"
    if ((ios_status)); then
        echo "cross-lint: the aarch64-apple-ios lint failed" >&2
        status=$ios_status
    fi
fi
exit "$status"
