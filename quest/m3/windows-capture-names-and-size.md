# [S] Use Windows display/camera names, filter phantom windows, and default MF cameras like v4l2

## Goal

On Windows (`rs/moq-video`), capture pickers report the human-readable names Windows shows for cameras and displays, filter out `Progman` and invisible phantom/tool windows, and open Media Foundation cameras without an explicit size at a sensible `1280x720`-class native mode matching `v4l2` / PipeWire instead of `640x480`.

Non-goals: breaking public `moq_video::capture` APIs.

## Plan

Consumer: `moq-dev/studio` (`moq-dev/studio#295`), tracked in [moq-dev/moq#10287](https://github.com/moq-dev/moq/issues/10287) and [moq-dev/moq#10286](https://github.com/moq-dev/moq/issues/10286).

Steps:
- **Capture names and window filtering (`#10287`):**
  - Cameras (`rs/moq-video/src/capture/mediafoundation.rs`): enrich generic `MF_DEVSOURCE_ATTRIBUTE_FRIENDLY_NAME` (e.g. `USB Video Device`) using Windows device/container display names when available.
  - Displays (`rs/moq-video/src/capture/wgc/native.rs`): use the monitor's Windows friendly name (`DisplayConfigGetDeviceInfo` / monitor description) rather than raw `szDevice` (`\\.\DISPLAY1`).
  - Windows (`rs/moq-video/src/capture/wgc/native.rs`): exclude `GetShellWindow()` (`Progman`) and non-capturable phantom/tool windows from enumeration.
- **Default Media Foundation camera size (`#10286`):**
  - When `config.width` / `config.height` are unset in `rs/moq-video/src/capture/mediafoundation.rs`, score `GetNativeMediaType` entries toward `1280x720` (matching `v4l2.rs` and `pipewire/camera.rs`) rather than taking index 0 (`640x480`) or forcing MF video-processing upscaling on a lower-resolution webcam.
- Verify on a real Windows host with camera, monitor, and desktop windows.

Public API: none. Wire: none.

## Hosts

- windows - requires a Windows host to verify DisplayConfig, WGC window filtering, and Media Foundation camera modes

## Required

- [A capture listing a picker can draw](/quest/0.23.0/capture-list.md) - modifies the same Windows listing files (`wgc/native.rs`, `mediafoundation.rs`)

## Closes

- [#10287](https://github.com/moq-dev/moq/issues/10287)
- [#10286](https://github.com/moq-dev/moq/issues/10286)
