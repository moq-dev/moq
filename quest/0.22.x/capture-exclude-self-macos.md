# [M] Exclude the current process from macOS display capture

## Goal

Expose an additive self-window exclusion option on `moq_video::capture::DisplaySelection` so macOS ScreenCaptureKit display capture leaves out every window owned by the calling process, including windows opened after capture starts. Existing display selections keep capturing the whole display. Windows, Linux X11 and Wayland, iOS ReplayKit, and other non-filtering backends return `Error::Unsupported` during setup when the option is requested.

The option covers the current process only. Caller-supplied platform window IDs and third-party application exclusion stay out of this quest. This unblocks `moq-dev/studio`'s `quest/m1/pin-capture-exclude.md`.

## Plan

Decided 2026-12-26 (maintainer pick, `/quest-import` of [moq-dev/moq#14288](https://github.com/moq-dev/moq/issues/14288)): ✅ add a `pub exclude_self: bool` field to the fenced `#[non_exhaustive]` `DisplaySelection`, defaulting to `false` in `default` and `new` so existing callers retain their behavior. Rejected caller-supplied platform window IDs because Studio needs the calling process and IDs would miss windows opened later. Rejected full third-party app-level exclusion for `0.22.x` because it waits on `capture-list` and belongs in the later `0.23` plan.

Verified state on `main`:

- `DisplaySelection` is `#[non_exhaustive]` with only `id` today in `rs/moq-video/src/capture/mod.rs:184-201`, so the new field can be added without breaking struct construction by downstream callers.
- macOS display capture in `rs/moq-video/src/capture/screencapture.rs:52-67` always calls `SCContentFilter::initWithDisplay_excludingWindows` with an empty window list. Application capture in `:86-109` already resolves `SCRunningApplication` values from `SCShareableContent`.
- `objc2-screen-capture-kit` 0.3.2 exposes `initWithDisplay_excludingApplications_exceptingWindows`, which accepts `SCRunningApplication` and therefore can express a process-level filter. Matching `SCRunningApplication::processID()` to `std::process::id()` excludes later windows of that application as well as windows present during setup.
- `capture::open` dispatches display capture to ScreenCaptureKit, WGC, X11, or ReplayKit in `rs/moq-video/src/capture/mod.rs:681-713`. WGC rejects unsupported source shapes in `wgc/native.rs:255`, and X11 rejects Wayland display selectors in `x11.rs:121-139`, but neither backend can filter the caller's windows.

Implementation and verification:

1. Thread `DisplaySelection::exclude_self` through `capture::open` and `screencapture::open_display`. On macOS, select the `SCRunningApplication` whose process ID equals `std::process::id()` and build the display filter with `initWithDisplay_excludingApplications_exceptingWindows` and an empty exception list. If the process is absent from shareable content, fail setup with a typed source error instead of silently capturing its windows.
2. Validate the option before backend permission, device, or frame work begins. Every non-macOS display backend returns `Error::Unsupported` at setup, while the existing unsupported-platform path stays typed and immediate. Keep the default path on `initWithDisplay_excludingWindows` so callers who did not opt in see no behavior change.
3. Add host-independent unit coverage for the setup validation and `DisplaySelection` defaults. The tests must exercise the unsupported result on every host without starting a capture backend. Add an ignored macOS ScreenCaptureKit test under `Hosts: macos` that opens a real display capture with the current process window visible, creates another window after the stream starts, and confirms neither window appears. It requires a desktop and the Screen Recording TCC grant.
4. Run the capture unit tests on the current host and the macOS manual or ignored test on a permitted Mac. Run `just check` and the repository's API diff check to verify the additive Rust API.

Public API: additive `DisplaySelection::exclude_self`. Wire: none.

## Hosts

- macos - ScreenCaptureKit and Screen Recording permission are required for the live ignored test
- linux - setup-level unsupported coverage
- windows - setup-level unsupported coverage

## Closes

- [#14288](https://github.com/moq-dev/moq/issues/14288)
