# [S] Split moq-video capture into capture-camera and capture-screen features

## Goal

Add additive `capture-camera` and `capture-screen` Cargo features to `moq-video` (keeping `capture = ["capture-camera", "capture-screen"]` intact) so camera-only consumers (such as `kixel-ai/kixel.ai`'s Linux peripherals connector) can capture from V4L2 / AVFoundation / Media Foundation without compiling `x11rb` + `x11rb-protocol`, ReplayKit, or screen-capture-only stacks.

Non-goals: breaking `moq-video`'s `capture` feature, changing `capture::Source` enum variants or method signatures across features, or emptying `moq-video`'s `default` features (tracked in `0.23` by [Empty default features on moq-video and moq-transcode](/quest/0.23/empty-media-default-features.md)).

## Plan

Decided 2026-12-25 (maintainer, `/quest-plan` backlog reconciliation & dep trims): ✅ split `moq-video`'s `capture` feature additively into `capture-camera` and `capture-screen` in `0.22.x` while keeping `capture = ["capture-camera", "capture-screen"]` so existing `capture` callers stay 100% compatible.

Verified state on `main`:
- `rs/moq-video/Cargo.toml:38-50`: `capture` enables Linux `dep:kodecs-v4l`, `dep:x11rb`, `dep:zune-jpeg`, and iOS `objc2-av-foundation` + `objc2-replay-kit` + `objc2-ui-kit` together; `pipewire` depends on `capture`.
- `rs/moq-video/Cargo.toml:283-299`: under `[target.'cfg(target_os="macos")'.dependencies]`, `block2`, `dispatch2`, `objc2`, `objc2-app-kit`, `objc2-av-foundation`, `objc2-core-graphics`, `objc2-foundation`, and `objc2-screen-capture-kit` are currently unconditional target dependencies, even though zero code outside `rs/moq-video/src/capture/` references them (`objc2-screen-capture-kit`, `objc2-app-kit`, and `objc2-core-graphics` are used only in `src/capture/screencapture.rs` and `src/capture/screencapture/cursor.rs`; `objc2-av-foundation` is used only in `src/capture/avfoundation.rs`).
- `rs/moq-video/src/capture/mod.rs:28-72,494-620`: camera backends (`v4l2`, `avfoundation`, `mediafoundation`) and screen/window/app backends (`x11`, `screencapture`, `replaykit`, `wgc`, `settle`) are already cleanly separated into distinct private modules behind `capture::open`, `cameras()`, `camera_modes()`, `displays()`, `windows()`, and `apps()`.
- `rs/moq-video/build.rs:5-11` and `rs/moq-video/src/{lib,convert,frame,frame_rate,encode/*}.rs` currently gate shared capture plumbing on `feature = "capture"`.

Steps:

1. In `rs/moq-video/Cargo.toml`:
   - Mark macOS capture dependencies (`block2`, `dispatch2`, `objc2`, `objc2-app-kit`, `objc2-av-foundation`, `objc2-core-graphics`, `objc2-foundation`, `objc2-screen-capture-kit`) `optional = true` under `[target.'cfg(target_os="macos")'.dependencies]` (matching `[target.'cfg(target_os="ios")'.dependencies]`) so macOS builds without capture or with only `capture-camera` stop compiling screen-only Apple frameworks.
   - Define `capture-camera = ["dep:kodecs-v4l", "dep:zune-jpeg", "dep:block2", "dep:dispatch2", "dep:objc2", "dep:objc2-av-foundation", "dep:objc2-foundation"]` (Linux V4L2 + `zune-jpeg`, macOS/iOS AVFoundation, Windows Media Foundation).
   - Define `capture-screen = ["dep:x11rb", "dep:block2", "dep:dispatch2", "dep:objc2", "dep:objc2-app-kit", "dep:objc2-core-graphics", "dep:objc2-foundation", "dep:objc2-replay-kit", "dep:objc2-screen-capture-kit", "dep:objc2-ui-kit"]` (Linux X11, macOS ScreenCaptureKit + AppKit/CoreGraphics cursor, iOS ReplayKit, Windows WGC).
   - Keep `capture = ["capture-camera", "capture-screen"]` and keep `pipewire` working cleanly (retaining `"capture"` or documenting exact camera/screen portal dependencies without breaking any existing `pipewire` caller).
2. Update `rs/moq-video/build.rs` and `#[cfg(...)]` attributes across `rs/moq-video/src/`:
   - Define clean cfg aliases in `build.rs` (e.g., `capture: { any(feature = "capture-camera", feature = "capture-screen") }`, `apple_camera: { all(any(target_os = "macos", target_os = "ios"), feature = "capture-camera") }`, `macos_screen: { all(target_os = "macos", feature = "capture-screen") }`, `ios_screen: { all(target_os = "ios", feature = "capture-screen") }`, `apple_capture: { any(apple_camera, macos_screen, ios_screen) }`) so shared capture scaffolding (`pub mod capture`, `FrameChannel`, `Stream`, `encode::publish_capture`, `frame.rs`, `convert.rs`, `frame_rate.rs`) compiles whenever either `capture-camera` or `capture-screen` is enabled.
   - Gate `v4l2` / `avfoundation` / `mediafoundation` on `feature = "capture-camera"` and `x11` / `screencapture` / `replaykit` / `wgc` / `settle` on `feature = "capture-screen"`.
   - Keep `capture::Source`, `cameras()`, `camera_modes()`, `displays()`, `windows()`, and `apps()` signatures identical under both sub-features, returning `Error::Unsupported(...)` cleanly when a caller requests a disabled capture kind at runtime.
3. Regenerate `Cargo.lock`, `rs/workspace-hack/Cargo.toml`, and `rs/Cargo.nix`. Confirm `cargo tree -p moq-video --no-default-features --features capture-camera -e normal` contains zero `x11rb` / `x11rb-protocol` crates on Linux and zero `objc2-screen-capture-kit` / `objc2-app-kit` / `objc2-core-graphics` crates on macOS (and zero `objc2-replay-kit` / `objc2-ui-kit` on iOS).
4. Add unit/compile checks covering `--no-default-features --features capture-camera`, `--no-default-features --features capture-screen`, and `--features capture`; run `just rs features`, `just api-diff --deny --changed=origin/main`, and `just ci`.

Public API: additive (`capture-camera` and `capture-screen` Cargo features in `moq-video`; `capture` remains their union). Wire: none.

## Closes

- [#14057](https://github.com/moq-dev/moq/issues/14057)

## Related

- [Disable default-features on macOS objc2-* crates in moq-video, moq-audio, and moq-mux](/quest/0.22.0/dep-trim/apple-objc2-features.md) - trims Apple `objc2-*` framework features
- [Empty default features on moq-video and moq-transcode](/quest/0.23/empty-media-default-features.md) - empties default codec features in `0.23`
