#!/usr/bin/env bash
# Run moq-video's ignored MediaCodec tests on the Android device or emulator adb
# reaches.
#
# MediaCodec is a service on the device, so nothing on the host can run these.
# The test binary is cross-compiled for the device's ABI, and cargo hands it to
# this same script (`--run`) as its target runner, which pushes it over adb
# beside the NDK's libc++_shared.so, which OpenH264 (C++) links, and runs it
# there. Any device works: a phone with USB debugging, a local emulator, or
# android.yml's x86_64 one. Software codecs are enough, so an emulator's Codec2
# `c2.android.avc.*` pair passes.
#
# `ANDROID_ABI` skips asking the device, so `ANDROID_ABI=x86_64 just rs
# android-test --no-run` compiles before any device is up. Arguments go to
# `cargo test`, ahead of the test filter.
set -euo pipefail

if [[ "${1:-}" == --run ]]; then
    bin=$2
    shift 2
    dir=/data/local/tmp/moq-video-test
    adb shell mkdir -p "$dir"
    adb push "$bin" "$MOQ_ANDROID_CXX" "$dir/" >/dev/null
    # adb joins its arguments into one remote shell command, so quote each one.
    # Since Android 7 its exit status is the test binary's.
    exec adb shell "$(printf '%q ' env "LD_LIBRARY_PATH=$dir" "$dir/$(basename "$bin")" "$@")"
fi

cd "$(git rev-parse --show-toplevel)"

abi=${ANDROID_ABI:-$(adb shell getprop ro.product.cpu.abi | tr -d '\r')}
case "$abi" in
    arm64-v8a) triple=aarch64-linux-android ;;
    x86_64) triple=x86_64-linux-android ;;
    *)
        echo "Unsupported Android ABI: '$abi'" >&2
        exit 1
        ;;
esac

ndk=${ANDROID_NDK_HOME:-${ANDROID_NDK_ROOT:-}}
MOQ_ANDROID_CXX=$(echo "$ndk"/toolchains/llvm/prebuilt/*/sysroot/usr/lib/"$triple"/libc++_shared.so)
if [[ ! -f "$MOQ_ANDROID_CXX" ]]; then
    echo "No libc++_shared.so for $triple under ANDROID_NDK_HOME ('$ndk')" >&2
    exit 1
fi
export MOQ_ANDROID_CXX

# API 26 is the floor the `mediacodec` feature builds against (see moq-video's
# Cargo.toml), matching `just rs android`. `openh264` is in, as in the bindings,
# so the automatic selection test shows MediaCodec ranks ahead of it. The runner
# goes in as `--config`, which outranks the runner cargo-ndk sets in the
# environment: that one pushes the binary without libc++_shared.so.
exec bash sh/local.sh cargo ndk -t "$abi" --platform 26 test --locked -p moq-video --features openh264 --lib \
    --config "target.$triple.runner = ['$PWD/sh/rs/android-test.sh', '--run']" "$@" \
    -- --ignored backend::mediacodec::tests:: decoder::tests::auto_prefers_hardware_over_openh264
