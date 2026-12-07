#!/usr/bin/env bash
# Run moq-video's ignored MediaCodec tests on the Android device or emulator adb
# reaches.
#
# MediaCodec is a service on the device, so nothing on the host can run these.
# The test binary is cross-compiled for the device's ABI, and cargo-ndk's test
# runner pushes it over adb and runs it there. Any device works: a phone with
# USB debugging, a local emulator, or android.yml's x86_64 one. Software codecs
# are enough, so an emulator's Codec2 `c2.android.avc.*` pair passes.
#
# `ANDROID_ABI` skips asking the device, so `ANDROID_ABI=x86_64 just rs
# android-test --no-run` compiles before any device is up. Arguments go to
# `cargo test`, ahead of the test filter.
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
# Cargo.toml), matching `just rs android`. `openh264` is in, as in the bindings,
# so the automatic selection test shows MediaCodec ranks ahead of it. `capture`
# links the Camera2 backend, though its test needs the CAMERA permission and
# stays out of the filter below.
exec bash sh/local.sh cargo ndk -t "$abi" --platform 26 test --locked -p moq-video --features openh264,capture --lib "$@" \
    -- --ignored backend::mediacodec::tests:: decoder::tests::auto_prefers_hardware_over_openh264
