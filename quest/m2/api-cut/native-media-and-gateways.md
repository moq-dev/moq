# [M] Clean up native media and gateway APIs (transcode, audio, video, hls, rtmp, webrtc, gst)

## Goal

Eliminate `moq-transcode`'s split GPU `device` config bug, fix `moq_audio::aec::Processor::stream_delay()`'s unset sentinel, remove third-party error and platform-handle leaks, delete dead exports, rename `moq-gst`'s GType and fence its enums, and align `moq-audio` and `moq-video` `encode::Capture` and `Producer::new` before `0.22.0` freezes them.

## Plan

Decided 2026-12-04 (maintainer, `/quest-plan` of the pre-`0.22.0` API cut, amended during review of [moq-dev/moq#10678](https://github.com/moq-dev/moq/pull/10678)): ✅ land the high-leverage native media/gateway fixes and `moq-audio`/`moq-video` `Capture` alignment in `m2`, keeping `moq_hls::Broadcaster::set_generation` + `Error::InvalidGeneration` (used by embedders splicing restarted publishers into the same broadcast to version segment URLs against shared caches), while deferring gateway `Import`/`Export` entry-point unification to [gateway-import-export-align](/quest/m3/gateway-import-export-align.md) in `m3` to avoid colliding with [moq-dev/moq#10185](https://github.com/moq-dev/moq/pull/10185) (rejected: including gateway unification in `m2`; removing `Broadcaster::set_generation`; deferring `Capture` alignment to `m3`; deferring all to `m3`). `moq_video::capture` listing rework stays in [capture-list](/quest/m3/capture-list.md) (PR [moq-dev/moq#10316](https://github.com/moq-dev/moq/pull/10316)), and `moq-audio::bus` stays public for `studio` (with its `assert!` panic fix in [api-audit-rust-and-ffi-fixes](/quest/m3/api-audit-rust-and-ffi-fixes.md)).

Scope:

1. **`moq-transcode` (`rs/moq-transcode/src/config.rs`, `rs/moq-cli/src/transcode.rs`):**
   - Replace `pub resize: moq_video::resize::Config` (a 3rd separate `device` field that caused `rs/moq-cli/src/transcode.rs:138-139` to set `decoder.device` and `encoder.device` while forgetting `resize.device` on multi-GPU VA-API) with `pub output: moq_video::Output` and derive the VA-API scaler render-node device from the shared VA-API render-node selection, while keeping separate V4L2 `--v4l2-encoder` and `--v4l2-decoder` device selections so dual-node V4L2 setups continue working.
2. **`moq-audio` and `moq-video` (`rs/moq-audio`, `rs/moq-video`):**
   - Change `moq_audio::aec::Processor::stream_delay()` (`rs/moq-audio/src/aec/processor.rs:234`) to return `Option<Duration>` instead of `Duration` (currently `unwrap_or_default()` conflates unset/auto with `0 ms`).
   - Align `moq-audio` and `moq-video` `encode::Capture` (currently opposite defaults and shapes: `retain` default `true` vs `on_demand` default `false`, nested vs flat `Options`) and align `Producer::new` (`&mut broadcast` vs `&broadcast`).
   - Remove dead `moq_video::Error::InvalidFramerate(u32)`.
   - Encapsulate or opaque-wrap third-party platform types `objc2_core_video::CVPixelBuffer` and `windows::ID3D11Texture2D` exposed in `rs/moq-video/src/frame.rs` (`:1668,2350`) so upgrading `objc2-core-video` or `windows` is not a semver break (verify `studio` / `obs` callers on macOS/Windows).
3. **Gateways (`rs/moq-hls`, `rs/moq-rtmp`, `rs/moq-webrtc`, `rs/moq-gst`):**
   - Hide `reqwest::Error` from `moq_hls::Error` (`:138`) and `moq_webrtc::Error` (`:52`), and drop `From<anyhow::Error>` from `moq_rtmp::Error` (`:36`).
   - Delete empty `moq_webrtc::client::Config {}`, and make `moq_rtmp::Receive` `pub(crate)`. Keep `moq_hls::Broadcaster::set_generation` and `Error::InvalidGeneration`.
   - In `rs/moq-gst`, rename GType `"GstMoqSinkConnectionStatus"` to `"GstMoqConnectionStatus"` and add `#[non_exhaustive]` on public enums.

Public API: breaking in `moq-transcode`, `moq-audio`, `moq-video`, `moq-hls`, `moq-rtmp`, `moq-webrtc`, and `moq-gst` (list every migration in `## Impact`). Wire: none.

## Related

- [Standardize gateway Import/Export APIs](/quest/m3/gateway-import-export-align.md) - post-cut gateway entry-point alignment after `moq-srt` lands
- [Non-breaking Rust and FFI fixes](/quest/m3/api-audit-rust-and-ffi-fixes.md) - owns `set_priority`, `bus::Strip::set_pan`, and `moq-gst` shared Tokio `RUNTIME`
