#!/usr/bin/env bash
# Run rs/moq-android-test's tests (moq-video's MediaCodec encoder and decoder),
# and moq-video's own unit tests that need the NDK, on the Android device or
# emulator adb reaches, as a plain shell process: the quick Rust-only loop.
# `just kt android-test` runs rs/moq-android-test's inside an app, as JUnit cases
# beside the Kotlin SDK's.
#
# MediaCodec is a service on the device, so nothing on the host can run these.
# The test binary is cross-compiled for the device's ABI, and cargo-ndk's test
# runner pushes it over adb and runs it there. Any device works: a phone with
# USB debugging, a local emulator, or android.yml's x86_64 one. Software codecs
# are enough, so an emulator's Codec2 `c2.android.avc.*` pair passes.
#
# `ANDROID_ABI` skips asking the device, so `ANDROID_ABI=x86_64 just rs
# android-test --no-run` compiles before any device is up. Arguments go to
# `cargo test`, so `-- round_trip` filters rs/moq-android-test's tests by name.
set -euo pipefail

cd "$(git rev-parse --show-toplevel)"

abi=${ANDROID_ABI:-$(adb shell getprop ro.product.cpu.abi | tr -d '\r')}
case "$abi" in
    arm64-v8a | x86_64) ;;
    *)
        echo "Unsupported Android ABI: '$abi'" >&2
        exit 1
        ;;
esac

# API 26 is the floor the `mediacodec` feature builds against (see moq-video's
# Cargo.toml), matching `just rs android`.
ndk_test=(bash sh/local.sh cargo ndk -t "$abi" --platform 26 test --locked --lib)
"${ndk_test[@]}" -p moq-android-test "$@"

# Only the encoder's NDK tests: the merge gate runs the rest of moq-video's on the
# host. libtest runs what any filter matches, so a caller's would widen this one.
build=()
for arg in "$@"; do
    [[ $arg == -- ]] && break
    build+=("$arg")
done
exec "${ndk_test[@]}" -p moq-video --features mediacodec ${build[@]+"${build[@]}"} -- encode::backend::mediacodec::
