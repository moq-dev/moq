#!/usr/bin/env bash
# Delete build artifacts and caches: sh/clean.sh [here|all]
#
# Only this checkout by default. The main and all linked worktrees have their own
# artifacts, and another agent is usually building in one: `cargo clean` under
# a running build fails it, and there is no telling a finished worktree from a
# busy one from out here. `all` is the explicit opt-in for an idle machine.
#
# Source is never touched, dirty or untracked: this deletes build output, not
# work. Nothing here reaches a machine-wide store (Nix, cargo/bun/uv home
# caches), because those are shared with every other checkout.
set -euo pipefail

scope=${1:-here}
case "$scope" in
    here | all) ;;
    *)
        echo "usage: sh/clean.sh [here|all]" >&2
        exit 2
        ;;
esac

cd "$(git rev-parse --show-toplevel)"

# Run this checkout's cleaner even for older branches. An unfinished
# Cargo.toml in one checkout must not prevent cleanup of the others.
if [[ "$scope" == all ]]; then
    cleaner="$PWD/sh/clean.sh"
    common=$(git rev-parse --path-format=absolute --git-common-dir)
    status=0
    clean_checkout() {
        echo "==> cleaning $1"
        if ! (cd "$1" && bash "$cleaner" here </dev/null); then
            echo "clean failed in $1" >&2
            status=1
        fi
    }
    clean_checkout "$PWD"
    git worktree list --porcelain -z | {
        while IFS= read -r -d '' field; do
            [[ "$field" == 'worktree '* ]] || continue
            wt=${field#worktree }
            # Skip this checkout, bare repos and stale worktree registrations.
            [[ ! "$wt" -ef . && -e "$wt/.git" && -f "$wt/Cargo.toml" ]] || continue
            [[ "$(git -C "$wt" rev-parse --path-format=absolute --git-common-dir)" -ef "$common" ]] || continue
            clean_checkout "$wt"
        done
        ((status == 0))
    }
    exit
fi

# Rust.
cargo clean

# Scratch space also holds locks, notes, and entire worktrees. Only these
# harness runs and size measurements are disposable.
if [[ ! -L .tmp ]]; then
    rm -rf .tmp/harness .tmp/remeasure-runs .tmp/ffi-size
fi

# The bun workspace spans the repo. Include the two CMake build trees,
# skipping checkout containers and scratch space.
find . \( -name .git -o -name .claude -o -name .worktrees -o -name .tmp \) -prune -o \
    -type d \( -name node_modules -o -name dist -o -name out -o -name pkg -o -name .wrangler \
    -o -path ./c/moq/build -o -path ./cpp/moq/build \) \
    -prune -exec rm -rf {} + -o -type f -name '*.tsbuildinfo' -exec rm -f {} +

# Python: the venv, release dist, bytecode, and the bindings maturin drops in.
rm -rf .venv py/.venv py/dist py/moq-ffi/moq_ffi/_uniffi
if [[ -d py ]]; then
    find py -name .claude -prune -o -type d -name __pycache__ -prune -exec rm -rf {} +
    find py -name .claude -prune -o -type f -name '*.pyc' -exec rm -f {} +
fi

# Kotlin: gradle output plus the bindings and native libs sh/kt generates.
if [[ -d kt ]]; then
    find kt -type d \( -name build -o -name .gradle -o -name .kotlin \) -prune -exec rm -rf {} +
fi
rm -rf kt/local.properties \
    kt/moq-ffi/src/jvmAndAndroidMain/kotlin/uniffi \
    kt/moq-ffi/src/jvmMain/resources \
    kt/moq-ffi/src/androidMain/jniLibs \
    kt/android-test/src/main/jniLibs

# Swift: SwiftPM output plus the XCFramework and bindings sh/swift lays down.
rm -rf swift/.build swift/.swiftpm swift/Package.resolved \
    swift/Sources/MoqFFI/Generated.swift swift/MoqFFI.xcframework

# Go: the gitignored bindings, native libs, and vendoring in go/.
rm -rf go/ffi/moq/moq.go go/ffi/moq/moq.h go/ffi/go.sum \
    go/ffi/vendor go/wrapper/go.sum go/wrapper/vendor

# Rendered drafts and their reference cache.
rm -rf drafts/draft-*.xml drafts/draft-*.txt drafts/draft-*.html drafts/.refcache

# Caches no one language owns: nix build result, direnv.
rm -rf result .direnv
