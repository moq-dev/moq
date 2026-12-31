#!/usr/bin/env bash
set -euo pipefail

if [[ "${GITHUB_ACTIONS:-}" != true && "${LOCAL_SUPERVISED:-}" != 1 ]]; then
    exec bash "$(dirname "$0")/../local.sh" bash "$0" "$@"
fi

# Build kt/android-test's instrumentation APK pair and run it on the Android
# device or emulator adb reaches: rs/moq-android-test's Rust tests, each its
# own JUnit case, beside the Kotlin SDK's on-device tests, all inside one app
# process. `just rs android-test` runs the same Rust tests as a plain shell
# process, plus moq-video's NDK unit test: the quicker loop when only Rust changed.
#
# Usage: sh/kt/android-test.sh [--build-only | --run-only]
#
# --build-only stops after building, printing the two APKs' paths, for a
# device farm or a device that comes up later. --run-only runs the APKs an
# earlier --build-only left, so a device runs exactly the build CI made before
# it booted. The ABI is `ANDROID_ABI`, else the device's, else (with
# --build-only and no device) arm64-v8a, which the farms' phones run.
#
# It never changes the device beyond installing and running the two APKs.
#
# Needs an NDK, an Android SDK, a JDK, and Gradle 9, all in
# `nix develop .#android-test`, which also carries an x86_64 emulator image.

build=true
run=true
while [[ $# -gt 0 ]]; do
    case $1 in
        --build-only)
            run=false
            shift
            ;;
        --run-only)
            build=false
            shift
            ;;
        -h | --help)
            sed -n '/^# Build kt/,/^# `nix develop/p' "$0" | sed 's/^# \{0,1\}//'
            exit 0
            ;;
        *)
            echo "Unknown option: $1" >&2
            exit 1
            ;;
    esac
done

if ! $build && ! $run; then
    echo "--build-only and --run-only exclude each other" >&2
    exit 1
fi

cd "$(git rev-parse --show-toplevel)"

gradle=(
    "${GRADLE_CMD:-gradle}" --stacktrace -p kt -Pandroid.enabled=true -Pandroid.test=true -Pmoqffi.version=0.0.0-dev
)
app_apk=kt/android-test/build/outputs/apk/debug/android-test-debug.apk
test_apk=kt/android-test/build/outputs/apk/androidTest/debug/android-test-debug-androidTest.apk

# Installs and runs the APKs as built, through adb as a device farm would,
# not Gradle's connectedDebugAndroidTest, which repackages whatever sources
# changed since the build (and AGP refuses to skip its packaging).
run_apks() {
    for apk in "$app_apk" "$test_apk"; do
        if [[ ! -f $apk ]]; then
            echo "android-test: no $apk; build it first with --build-only" >&2
            exit 1
        fi
    done
    adb install -r -t "$app_apk"
    adb install -r -t "$test_apk"
    # `am instrument` exits 0 whatever the tests did; JUnit's summary is the
    # verdict, a crashed process prints none, and an empty suite runs nothing.
    local out
    out=$(adb shell am instrument -w dev.moq.androidtest.test/androidx.test.runner.AndroidJUnitRunner | tr -d '\r')
    echo "$out"
    grep -Eq '^OK \([1-9][0-9]* tests?\)$' <<<"$out"
}

if ! $build; then
    run_apks
    exit
fi

if [[ -n "${ANDROID_ABI:-}" ]]; then
    abi=$ANDROID_ABI
else
    abi=$(adb shell getprop ro.product.cpu.abi 2>/dev/null | tr -d '\r') || true
    if [[ -z $abi ]] && ! $run; then
        abi=arm64-v8a
    elif [[ -z $abi ]]; then
        echo "No single adb device reports its ABI: set ANDROID_SERIAL to pick one, or ANDROID_ABI" >&2
        exit 1
    fi
fi
case "$abi" in
    arm64-v8a | x86_64) ;;
    *)
        echo "Unsupported Android ABI: '$abi'" >&2
        exit 1
        ;;
esac

ffi_libs=kt/moq-ffi/src/androidMain/jniLibs
test_libs=kt/android-test/src/main/jniLibs
# Only this ABI's, so an earlier run's libraries don't ride along.
rm -rf "$ffi_libs" "$test_libs"

# API 26 is the floor the bindings' MediaCodec builds against, as in `just rs android`.
cargo ndk -t "$abi" --platform 26 -o "$ffi_libs" build-ffi --lib
cargo ndk -t "$abi" --platform 26 -o "$test_libs" build --locked -p moq-android-test --lib

# The bindings for the library just built, as sh/kt/generate.sh makes them for
# the host's: UniFFI reads them out of any target's library.
bindings=$(mktemp -d)
trap 'rm -rf "$bindings"' EXIT
cargo run --locked --bin uniffi-bindgen --features cli -- \
    generate --library "$ffi_libs/$abi/libmoq_ffi.so" --language kotlin --no-format \
    --config rs/moq-ffi/uniffi-kotlin.toml --out-dir "$bindings"
mkdir -p kt/moq-ffi/src/jvmAndAndroidMain/kotlin/uniffi/moq
cp "$bindings/uniffi/moq/moq.kt" kt/moq-ffi/src/jvmAndAndroidMain/kotlin/uniffi/moq/moq.kt

"${gradle[@]}" :android-test:assembleDebug :android-test:assembleDebugAndroidTest

echo "app:  $app_apk"
echo "test: $test_apk"
$run || exit 0

run_apks
