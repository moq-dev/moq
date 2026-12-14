# [S] Make macOS moq-video capture::open and Driver::run Send

## Goal

Make `moq_video::capture::open`, `capture::Stream`, and `moq_video::encode::Driver::run` (`publish_capture`) `Send` on macOS, enabling compile-time `Send` assertions on macOS with audited Objective-C thread-safety invariants for AVFoundation and ScreenCaptureKit guards so macOS apps can `tokio::spawn` video capture like Linux, Windows, and `moq-audio`, without changing iOS capture or capture formats.

## Plan

Imported 2026-12-07 from [moq-dev/moq#11081](https://github.com/moq-dev/moq/issues/11081) (follow-up to [moq-dev/moq#11046](https://github.com/moq-dev/moq/pull/11046)). Placed in `0.22.x-later` as a Wave 2 additive `Send` impl on macOS.

Verified `!Send` blockers on `main`:
- `rs/moq-video/src/capture/mod.rs:28-31`: `Keepalive` is `Box<dyn Any>` on macOS instead of `Box<dyn Any + Send>`.
- `rs/moq-video/src/encode/capture.rs:471-472, 597-602`: `assert_driver_send` is `#[cfg(not(apple))]`, and `Driver::run` documents macOS as `!Send`.
- `rs/moq-video/src/capture/avfoundation.rs:69-159, 179-216, 332-368`: `SessionGuard` holds `!Send` `Retained<AVCaptureSession>`, `Retained<Delegate>`, `DispatchRetained<DispatchQueue>` (and its `Drop` calls `NSNotificationCenter::removeObserver` + `stopRunning`); `ensure_camera_access` holds `media: &AVMediaType` and `handler: RcBlock` across `timeout(...).await`; `open` holds Objective-C objects and `guard` across `chan.recv().await`.
- `rs/moq-video/src/capture/screencapture.rs:47-103, 147-219, 352-413`: `open_display`/`open_window`/`open_app` hold `!Send` ScreenCaptureKit objects across `.await`; `open` holds `!Send` locals and `StreamGuard` across `start_capture().await` and `chan.recv().await`; `start_capture` holds `stream` and `RcBlock` across `.await`.

Implementation guidance:
- Follow the proven pattern from `#11046` in `rs/moq-audio/src/capture/screencapture.rs:85-95, 212-238, 453-475`: scope `!Send` Objective-C locals synchronously inside helper builders before `.await`, return `impl Future<...> + Send + use<>` from callback wrappers like `start_capture` and `ensure_camera_access`, and audit `StreamGuard` and `SessionGuard` drop safety (proving `unsafe impl Send` with a `SAFETY:` comment, or hopping teardown onto a dedicated dispatch queue if `AVCaptureSession::stopRunning` / `NSNotificationCenter::removeObserver` requires it).
- Restore `+ Send` on `Keepalive` on macOS and enable compile-time `Send` assertions for `capture::open`, `capture::Stream`, and `encode::Driver::run` on macOS.
- Verify on macOS (`just rs macos` / macOS `cargo test -p moq-video`).

Public API: additive `Send` impl on macOS for `moq_video::capture::open`, `capture::Stream`, and `encode::Driver::run`. Wire: none.

## Hosts

- macos - AVFoundation and ScreenCaptureKit backends compile and test on macOS

## Closes

- [#11081](https://github.com/moq-dev/moq/issues/11081)
