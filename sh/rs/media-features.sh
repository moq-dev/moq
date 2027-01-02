#!/usr/bin/env bash
set -euo pipefail

if [[ "${GITHUB_ACTIONS:-}" != true && "${LOCAL_SUPERVISED:-}" != 1 ]]; then
    exec bash "$(dirname "$0")/../local.sh" bash "$0" "$@"
fi

all=0
if [[ $# == 1 && $1 == --all ]]; then
    all=1
elif [[ $# != 0 ]]; then
    echo 'usage: just rs media-features [--all]' >&2
    exit 2
fi

# shellcheck source=sh/checks.sh
source "$(dirname "${BASH_SOURCE[0]}")/../checks.sh"

targets=(--tests)
if ((all)); then targets=(--all-targets); fi

check() {
    run cargo check --locked "${targets[@]}" "$@"
}

# Resolved for Linux, the platform every asserted dependency targets: kodecs-nvenc
# and cpal's PipeWire host are Linux-only, so a host-native graph would fail
# the proof on macOS or Windows.
tree() {
    cargo tree --locked --prefix none -e normal --target x86_64-unknown-linux-gnu "$@"
}

require_crate() {
    local graph=$1 crate=$2 label=$3
    if ! grep -Eq "^${crate} v" <<<"$graph"; then
        echo "media features: $label must contain $crate" >&2
        failed+=("$label must contain $crate")
    fi
}

forbid_crate() {
    local graph=$1 crate=$2 label=$3
    if grep -Eq "^${crate} v" <<<"$graph"; then
        echo "media features: $label unexpectedly contains $crate" >&2
        failed+=("$label unexpectedly contains $crate")
    fi
}

# Minimal shapes and the off-default VPX backend always compile and test, and
# the dependency absence contracts always run. --all, which `just rs features`
# passes, also compiles each positive path in isolation.
check -p moq-video --no-default-features
minimal=$(tree -p moq-video --no-default-features)
for crate in openh264 openh264-sys2 wgpu cpal; do
    forbid_crate "$minimal" "$crate" "moq-video minimal"
done
run cargo nextest run --locked -p moq-video --no-default-features
run cargo nextest run --locked -p moq-video --no-default-features --features kodecs-h264-encode -E 'test(/kodecs_h264/)'

# Build each capture API in isolation, including the legacy umbrella feature.
for feature in capture-camera capture-screen capture; do
    run cargo nextest run --locked -p moq-video --no-default-features --features "$feature" --test integration -E 'test(/^capture::/)'
done
# One source alone must leave no dead code. The host lints its tests too, and the
# cross lint covers macOS, Windows, and iOS.
for feature in capture-camera capture-screen; do
    run cargo clippy --locked -p moq-video --lib --tests --no-default-features --features "$feature" -- -D warnings
done
if [[ "$OSTYPE" == darwin* || "$OSTYPE" == msys* || "$OSTYPE" == cygwin* ]] && ! command -v nix >/dev/null; then
    echo "media features: skipping cross-lint without Nix on $OSTYPE"
else
    for features in "" capture-camera capture-screen capture render; do
        run sh/rs/cross-lint.sh --lib-only --package moq-video --no-default-features --features "$features"
    done
fi
camera=$(tree -p moq-video --no-default-features --features capture-camera)
screen=$(tree -p moq-video --no-default-features --features capture-screen)
both=$(tree -p moq-video --no-default-features --features capture)
for crate in kodecs-v4l zune-jpeg; do
    require_crate "$camera" "$crate" "moq-video camera capture"
    forbid_crate "$screen" "$crate" "moq-video screen capture"
    require_crate "$both" "$crate" "moq-video capture"
done
for crate in x11rb x11rb-protocol; do
    forbid_crate "$camera" "$crate" "moq-video camera capture"
    require_crate "$screen" "$crate" "moq-video screen capture"
    require_crate "$both" "$crate" "moq-video capture"
done

# Resolve Apple frameworks on their own targets, even on a Linux builder.
for target in aarch64-apple-darwin aarch64-apple-ios; do
    apple=(cargo tree --locked --prefix none -e normal --target "$target" -p moq-video --no-default-features)
    camera=$("${apple[@]}" --features capture-camera)
    screen=$("${apple[@]}" --features capture-screen)
    require_crate "$camera" objc2-av-foundation "$target camera capture"
    forbid_crate "$screen" objc2-av-foundation "$target screen capture"
    if [[ $target == aarch64-apple-darwin ]]; then
        frameworks=(objc2-screen-capture-kit objc2-app-kit objc2-core-graphics)
    else
        frameworks=(objc2-replay-kit objc2-ui-kit)
    fi
    for crate in "${frameworks[@]}"; do
        forbid_crate "$camera" "$crate" "$target camera capture"
        require_crate "$screen" "$crate" "$target screen capture"
    done
done

# Hardware codecs and the Vulkan Video shader compiler stay out of default
# builds. Each native backend is selected explicitly below.
defaults=$(tree -p moq-video)
for crate in kodecs-nvenc kodecs-v4l kodecs-vaapi naga; do
    forbid_crate "$defaults" "$crate" "moq-video defaults"
done
if [[ $(uname -s) == Linux ]]; then
    run cargo nextest run --locked -p moq-video --no-default-features --features vulkan-video -E 'test(/::vulkan::codec::/)'
fi

if ((all)); then check -p moq-video --no-default-features --features openh264; fi
software=$(tree -p moq-video --no-default-features --features openh264)
require_crate "$software" openh264 "moq-video software-only"
require_crate "$software" openh264-sys2 "moq-video software-only"
forbid_crate "$software" wgpu "moq-video software-only"

if ((all)); then check -p moq-video --no-default-features --features nvidia; fi
native=$(tree -p moq-video --no-default-features --features nvidia)
require_crate "$native" kodecs-nvenc "moq-video native-only"
for crate in openh264 openh264-sys2 wgpu; do
    forbid_crate "$native" "$crate" "moq-video native-only"
done

# libvpx comes from the build host (the Nix dev shell here), so the default
# check never compiles this backend. Its tests decode committed fixtures and
# need no hardware, so they run here rather than waiting for the nightly.
check -p moq-video --no-default-features --features vpx
vpx=$(tree -p moq-video --no-default-features --features vpx)
require_crate "$vpx" libvpx-native-sys "moq-video VP8/VP9"
for crate in openh264 openh264-sys2 wgpu; do
    forbid_crate "$vpx" "$crate" "moq-video VP8/VP9"
done
run cargo nextest run --locked -p moq-video --no-default-features --features vpx -E 'test(/::vpx::/)'

# The portals' D-Bus handshake must get through a Flatpak's proxy. libpipewire
# keeps the `pipewire` feature out of the gate's test build, so it runs here.
run cargo nextest run --locked -p moq-video --no-default-features --features pipewire -E 'test(portal_handshake)'

if ((all)); then check -p moq-video --no-default-features --features render; fi
render=$(tree -p moq-video --no-default-features --features render)
require_crate "$render" wgpu "moq-video rendering"
# Only the platform's own wgpu backend: glow and khronos-egl are the GL one.
for crate in openh264 openh264-sys2 glow khronos-egl; do
    forbid_crate "$render" "$crate" "moq-video rendering"
done

check -p moq-transcode --no-default-features
transcode_minimal=$(tree -p moq-transcode --no-default-features)
for crate in openh264 openh264-sys2 wgpu kodecs-nvenc; do
    forbid_crate "$transcode_minimal" "$crate" "moq-transcode minimal"
done

if ((all)); then check -p moq-transcode --no-default-features --features openh264; fi
transcode_software=$(tree -p moq-transcode --no-default-features --features openh264)
require_crate "$transcode_software" openh264 "moq-transcode software-only"
forbid_crate "$transcode_software" wgpu "moq-transcode software-only"

if ((all)); then check -p moq-transcode --no-default-features --features nvidia; fi
transcode_native=$(tree -p moq-transcode --no-default-features --features nvidia)
require_crate "$transcode_native" kodecs-nvenc "moq-transcode native-only"
for crate in openh264 openh264-sys2 wgpu; do
    forbid_crate "$transcode_native" "$crate" "moq-transcode native-only"
done

transcode_defaults=$(tree -p moq-transcode)
for crate in kodecs-nvenc kodecs-v4l kodecs-vaapi; do
    forbid_crate "$transcode_defaults" "$crate" "moq-transcode defaults"
done

check -p moq-watch --no-default-features
watch_minimal=$(tree -p moq-watch --no-default-features)
for crate in openh264 openh264-sys2 wgpu cpal kodecs-nvenc; do
    forbid_crate "$watch_minimal" "$crate" "moq-watch minimal"
done

# Additional decoders, rendering and speaker output are opt-in.
watch_defaults=$(tree -p moq-watch)
for crate in openh264 openh264-sys2 wgpu cpal kodecs-nvenc; do
    forbid_crate "$watch_defaults" "$crate" "moq-watch defaults"
done

check -p moq-audio --no-default-features --features pipewire
audio_host=$(tree -p moq-audio --no-default-features --features pipewire)
forbid_crate "$audio_host" cpal "moq-audio host-only"

if ((all)); then check -p moq-audio --no-default-features --features capture,pipewire; fi
audio_capture=$(tree -p moq-audio --no-default-features --features capture,pipewire)
require_crate "$audio_capture" cpal "moq-audio PipeWire capture"

# A WebRTC embedder can supply its own HTTP handlers and bind a dedicated UDP port.
webrtc_minimal=$(tree -p moq-webrtc --no-default-features)
for crate in moq-tokio kuic reqwest axum; do
    forbid_crate "$webrtc_minimal" "$crate" "moq-webrtc minimal"
done
webrtc_client=$(tree -p moq-webrtc --no-default-features --features client)
for crate in moq-tokio kuic; do
    forbid_crate "$webrtc_client" "$crate" "moq-webrtc client"
done

# A gateway compiles only the containers it carries.
rtmp=$(tree -p moq-rtmp)
srt=$(tree -p moq-srt)
rtsp=$(tree -p moq-rtsp)
for crate in ebml-iterable webm-iterable roxmltree; do
    forbid_crate "$rtmp" "$crate" "moq-rtmp"
    forbid_crate "$srt" "$crate" "moq-srt"
    forbid_crate "$rtsp" "$crate" "moq-rtsp"
done
for crate in crc isolang kodecs-mpegts; do
    forbid_crate "$rtmp" "$crate" "moq-rtmp"
    require_crate "$srt" "$crate" "moq-srt"
    forbid_crate "$rtsp" "$crate" "moq-rtsp"
done

# A crate that reads CMAF tracks refuses them without `mp4`.
for crate in libmoq moq-audio moq-cli moq-ffi moq-gst moq-hls moq-transcode moq-video moq-watch moq-webrtc; do
    mux=$(tree -p "$crate" --no-default-features --format '{p} [{f}]' | grep '^moq-mux v' || true)
    if ! grep -Eq '[[,]mp4[],]' <<<"$mux"; then
        echo "media features: $crate must enable moq-mux/mp4" >&2
        failed+=("$crate must enable moq-mux/mp4")
    fi
done

finish
echo "media features: dependency contracts ok"
