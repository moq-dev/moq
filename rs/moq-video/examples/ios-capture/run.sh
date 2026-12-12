#!/usr/bin/env bash
# Build the iOS capture probe into an app and launch it, printing its console
# until the probe finishes (about 90 seconds). On a Mac with Xcode.
#
# Usage:
#   run.sh sim
#   run.sh device PROFILE IDENTITY DEVICE
#
# `sim` runs on the booted simulator, which has no camera, so only the screen
# half captures there. `device` signs with IDENTITY (a codesigning identity,
# such as "Apple Development: Name (TEAMID)") and PROFILE (an iOS development
# provisioning profile covering dev.moq.video.capture-probe, or a wildcard),
# installs on DEVICE (an identifier `xcrun devicectl list devices` prints),
# and launches there.
set -euo pipefail

here=$(cd "$(dirname "$0")" && pwd)
cd "$(git -C "$here" rev-parse --show-toplevel)"

mode=${1:?usage: run.sh sim | device PROFILE IDENTITY DEVICE}
case "$mode" in
    sim) target=aarch64-apple-ios-sim sdk=iphonesimulator triple=arm64-apple-ios17.0-simulator ;;
    device) target=aarch64-apple-ios sdk=iphoneos triple=arm64-apple-ios17.0 ;;
    *)
        echo "unknown mode $mode: sim or device" >&2
        exit 2
        ;;
esac

# The frameworks and libraries the static library needs, which rustc prints
# rather than records in the archive.
libs=$(cargo rustc --locked -p moq-video --example ios-capture --features capture --target "$target" \
    -- --print native-static-libs 2>&1 | sed -n 's/.*native-static-libs: //p' | tail -1)
target_dir=$(cargo metadata --format-version 1 --no-deps | python3 -c 'import json, sys; print(json.load(sys.stdin)["target_directory"])')
lib="$target_dir/$target/debug/examples/libios_capture.a"

work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
app="$work/Probe.app"
mkdir "$app"
cp "$here/Info.plist" "$app/"
# shellcheck disable=SC2086 # the printed libraries are separate arguments
xcrun --sdk "$sdk" swiftc -parse-as-library -target "$triple" "$here/App.swift" "$lib" $libs -o "$app/Probe"

bundle=dev.moq.video.capture-probe
case "$mode" in
    sim)
        codesign --force --sign - "$app"
        xcrun simctl install booted "$app"
        xcrun simctl launch --console-pty --terminate-running-process booted "$bundle"
        ;;
    device)
        profile=${2:?a provisioning profile}
        identity=${3:?a codesigning identity}
        device=${4:?a device identifier}
        cp "$profile" "$app/embedded.mobileprovision"
        security cms -D -i "$profile" >"$work/profile.plist"
        /usr/libexec/PlistBuddy -x -c 'Print :Entitlements' "$work/profile.plist" >"$work/entitlements.plist"
        codesign --force --sign "$identity" --entitlements "$work/entitlements.plist" "$app"
        xcrun devicectl device install app --device "$device" "$app"
        xcrun devicectl device process launch --console --terminate-existing --device "$device" "$bundle"
        ;;
esac
