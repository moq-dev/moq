# [L] Platform-neutral capture handle in moq-ffi and its language wrappers

## Goal

`rs/moq-ffi` enables `moq-video`'s `capture` feature and exposes a clean, platform-neutral capture and control handle (device enumeration, starting `moq-video`'s `publish_capture`, observing status, stopping, and applying runtime control updates) mirrored across all six shipped `moq-ffi`-backed language wrappers (`kt/`, `swift/`, `py/`, `go/`, `dart/`, `cpp/moq/`) plus the generated `c/moq` wrapper per Cross-Package Sync, so desktop capture, Android camera/screen capture, and capture rotation all build on one shared FFI seam.

Non-goals: hand-written `rs/libmoq` C API expansion (shipped `0.22.x` C `rs/libmoq` is in maintenance-only mode ahead of replacement by generated `c/moq` in [ffi-exporter](/quest/m3/ffi-exporter/switch-bindings.md)), Android `MediaProjection` JNI surface plumbing ([Android screen capture](/quest/0.22.x-later/android-screen-capture.md)), or Android sensor+display rotation math ([Android capture rotation](/quest/0.22.x-later/android-capture-rotation.md)).

## Plan

Decided 2026-12-07 (maintainer, `/quest-plan`): ✅ extract the shared platform-neutral `moq-ffi` capture handle and `moq-ffi` wrapper rollout out of [Android screen capture](/quest/0.22.x-later/android-screen-capture.md) into this prerequisite quest so Android `MediaProjection` and [Android capture rotation](/quest/0.22.x-later/android-capture-rotation.md) both depend cleanly on one cross-platform capture API without overloading Android-specific work or risking an Android-warped API, and without adding new features to retiring `rs/libmoq` (rejected: keeping the wrapper rollout inside `android-screen-capture.md`; scoping rotation to Rust-only; Drop).

Steps:
- Enable `moq-video`'s `capture` feature in `rs/moq-ffi/Cargo.toml` (gating platform backends cleanly so every target `moq-ffi` compiles for keeps building).
- Design and expose the platform-neutral capture API in `rs/moq-ffi/src/video.rs`:
  - Device/source listing (`cameras`, `displays`, `windows`, `apps` matching `rs/moq-video/src/capture/mod.rs`), using open-set / selector patterns per `rs/moq-ffi/AGENTS.md`.
  - Turnkey capture publishing wrapping `moq_video::encode::publish_capture` (config, renditions, `on_demand`, bandwidth, and a handle that exposes both lifecycle/status and runtime control mutations for follow-ups like rotation without breaking the handle shape).
- Mirror the capture handle across the six shipped `moq-ffi`-backed language wrappers (`kt/`, `swift/`, `py/moq-rs`, `go/`, `dart/`, `cpp/moq/`) and the unreleased generated `c/moq` wrapper (explicitly excluding retiring `0.22.x` `rs/libmoq`, whose C API is replaced by `c/moq` in `0.23`), and update docs per `AGENTS.md` Cross-Package Sync.
- Add unit/integration tests and run `just check` and `just test interop --all`.

Public API: additive capture handle and device listing in `moq-ffi` and its language wrappers (`kt/`, `swift/`, `py/`, `go/`, `dart/`, `cpp/moq/`, and unreleased `c/moq`; shipped `0.22.x` `rs/libmoq` excluded; patch-safe in `0.22.x-later`). Wire: none.
