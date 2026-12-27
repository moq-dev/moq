# [S] Expose resolved video decoder backend name on MoqVideoConsumer

## Goal

Expose the resolved video decoder backend name on `MoqVideoConsumer` via an additive `backend_name()` method in `moq-ffi` and all 5 UniFFI SDK wrappers (`cpp/moq`, `py/moq-rs`, `go/wrapper`, `swift`, `kt/moq`) so native players and diagnostics (such as OBS source stats) can report which decoder backend opened for a subscribed rendition.

Non-goals: exposing backend names on video encoders or producers (`MoqVideoEncoder`, `MoqVideoProducer`); changing `MoqVideoDecodedFrame::surface()` or adding silent CPU fallback (surface vs. CPU delivery is already reported per frame via `MoqVideoDecodedFrame::surface()`, and `MoqVideoConsumer::subscribe` fails loud with `MoqError::Unsupported` when `output.surface` cannot use VideoToolbox); changing wire formats or breaking `0.22.x` APIs.

## Plan

Decided 2026-12-26 (maintainer): ✅ add additive `backend_name()` on `MoqVideoConsumer` only (not encoder/producer) across `rs/moq-ffi` and all 5 UniFFI SDK wrappers (`cpp/moq`, `py/moq-rs`, `go/wrapper`, `swift`, `kt/moq`), capturing `backend: String` at `subscribe` so `backend_name()` reads lock-free even concurrently with `next()` or after `cancel()` (rejected: also adding encoder/producer backend names in this quest; adding a field to an existing UniFFI record, which breaks `sh/api-diff` during `0.22.x`).

Verified state on `main`:
- `rs/moq-video/src/decode/consumer.rs:255-257`: `moq_video::decode::Consumer::name(&self) -> &str` already exposes the resolved backend name from `decode::Sink::open` (e.g. `"videotoolbox"`, `"openh264"`, `"vaapi"`, `"mediafoundation"`, `"mediacodec"`, `"v4l2"`, `"nvdec"`).
- `rs/moq-ffi/src/video.rs:1221-1244`: `MoqVideoConsumer` holds only `task: crate::ffi::Task<VideoConsumerInner>`; `MoqVideoConsumer::subscribe` (`rs/moq-ffi/src/video.rs:1307-1360`) receives the constructed `moq_video::decode::Consumer` before wrapping it in `Task::new(...)`.
- `rs/moq-ffi/src/video.rs:1150-1161` and `1289-1305`: `MoqVideoDecodedFrame::surface()` already distinguishes native `PixelBuffer` frames from CPU `I420` frames (`None`), and `decoder_output` rejects `surface: true` with `MoqError::Unsupported` when native surface output is unavailable.
- `sh/api-diff/breaks.awk:92-95` and `rs/moq-ffi/AGENTS.md`: adding a method on an existing `uniffi::Object` (`MoqVideoConsumer`) is strictly additive during `phase = "additive"`.

Steps:

1. **Expose `backend_name()` in `rs/moq-ffi/src/video.rs`**:
   - Store `backend: String` directly on `MoqVideoConsumer` beside `task`, initialized from `consumer.name().to_owned()` inside `MoqVideoConsumer::subscribe` (`rs/moq-ffi/src/video.rs:1349-1359`) before moving `consumer` into `VideoConsumerInner`.
   - Add `pub fn backend_name(&self) -> String` on `#[uniffi::export] impl MoqVideoConsumer` returning `self.backend.clone()`. Because `backend` is immutable on the outer object, `backend_name()` is synchronous, lock-free, and infallible: it never competes with an awaited `next()` and continues returning the resolved name after `cancel()`.
   - Add unit tests in `rs/moq-ffi/src/video.rs` (`decode_tests`) verifying `backend_name()` returns the resolved backend (e.g. `"openh264"` when subscribed with `MoqVideoBackend::Software`), succeeds while a `next()` call is parked, and returns the same name after `cancel()`.
2. **Update all 5 UniFFI SDK wrappers together (`AGENTS.md` Cross-Package Sync & `quest context uniffi`)**:
   - **C++ (`cpp/moq`)**: generated directly by `uniffi-bindgen-cpp` (`cpp/moq/uniffi.toml` strips `Moq`), exposing `moq::VideoConsumer::backend_name() const -> std::string`. Exercise it in `cpp/moq/test/` (`probe.cpp` or a video decode test).
   - **Python (`py/moq-rs/moq/video.py`)**: regenerate `py/moq-ffi` bindings; add `Consumer.backend_name(self) -> str` returning `self._inner.backend_name()`, with test coverage in `py/moq-rs/tests/`.
   - **Go (`go/wrapper/video/video.go`)**: regenerate Go FFI bindings; add `func (d *Consumer) BackendName() string { return d.inner.BackendName() }`, with test coverage in `go/wrapper/video/`.
   - **Swift (`swift/Sources/Moq/Video.swift`)**: regenerate Swift bindings; add `public func backendName() -> String { ffi.backendName() }` on `Video.Consumer`, with test coverage in `swift/Tests/`.
   - **Kotlin (`kt/moq/src/jvmAndAndroidMain/kotlin/dev/moq/video/Video.kt`)**: regenerate Kotlin bindings; add `fun backendName(): String = inner.backendName()` on `dev.moq.video.Consumer`, with test coverage in `kt/moq/src/`.
3. **Verify**:
   - Run `just api-diff --deny --changed=origin/main` (strictly additive).
   - Run `just test interop --all` (required for `moq-ffi` changes).
   - Run `just check` and `just ci`.

Public API: additive (`MoqVideoConsumer::backend_name(&self) -> String` in `moq-ffi`, mirrored as `moq::VideoConsumer::backend_name()`, Python `video.Consumer.backend_name()`, Go `(*video.Consumer).BackendName()`, Swift `Video.Consumer.backendName()`, and Kotlin `dev.moq.video.Consumer.backendName()`). Wire: none.

## Closes

- [#14341](https://github.com/moq-dev/moq/issues/14341)

## Related

- [Expose MoqVideoDecoderOutput.estimate and C implementation tokens](/quest/0.23/ffi-video-estimate-and-c-implementation-tokens.md) - sibling `MoqVideoConsumer` diagnostic addition deferred to `0.23`
