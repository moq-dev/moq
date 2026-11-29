#!/usr/bin/env bash
# Run moq-video's ignored MediaCodec tests on the Android device or emulator adb
# reaches.
#
# MediaCodec is a service on the device, so nothing on the host can run these.
# The test binary is cross-compiled for the device's ABI, then pushed over adb
# beside the NDK's libc++_shared.so, which OpenH264 (C++) links, and run there.
# cargo-ndk replaces any configured runner with its own, which pushes the binary
# alone, so this script pushes and runs it itself. Any device works: a phone
# with USB debugging, a local emulator, or android.yml's x86_64 one. Software
# codecs are enough, so an emulator's Codec2 `c2.android.avc.*` pair passes.
#
# `ANDROID_ABI` skips asking the device, so `ANDROID_ABI=x86_64 just rs
# android-test --no-run` compiles before any device is up. Arguments go to
# `cargo test`.
set -euo pipefail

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

run=true
for arg; do
    [[ "$arg" == --no-run ]] && run=false
done

# API 26 is the floor the `mediacodec` feature builds against (see moq-video's
# Cargo.toml), matching `just rs android`. `openh264` is in, as in the bindings,
# so the automatic selection test shows MediaCodec ranks ahead of it.
build=(cargo ndk -t "$abi" --platform 26 test --locked -p moq-video --features openh264 --lib "$@")
if $run; then
    build+=(--no-run)
fi
bash sh/local.sh "${build[@]}"
$run || exit 0

# Replays the build above from cache to ask where cargo put the test binary.
bin=$("${build[@]}" --message-format=json |
    jq -r 'select(.reason == "compiler-artifact" and .profile.test) | .executable // empty' | tail -1)
ndk=${ANDROID_NDK_HOME:-${ANDROID_NDK_ROOT:-}}
cxx=$(echo "$ndk"/toolchains/llvm/prebuilt/*/sysroot/usr/lib/"$triple"/libc++_shared.so)
if [[ -z "$bin" || ! -f "$cxx" ]]; then
    echo "no test binary ('$bin') or no libc++_shared.so for $triple under ANDROID_NDK_HOME ('$ndk')" >&2
    exit 1
fi

dir=/data/local/tmp/moq-video-test
adb shell mkdir -p "$dir"
adb push "$bin" "$cxx" "$dir/" >/dev/null
# adb joins its arguments into one remote shell command, so quote each one.
# Since Android 7 its exit status is the test binary's.
exec adb shell "$(printf '%q ' env "LD_LIBRARY_PATH=$dir" "$dir/$(basename "$bin")" \
    --ignored backend::mediacodec::tests:: decoder::tests::auto_prefers_hardware_over_openh264)"
