# [M] Add scale-less tracks and error parity to libmoq before 0.22 freeze

## Goal

Before `libmoq` ships its final hand-written `0.22.0` release ahead of `moq-c`, allow creating scale-less raw tracks, bring protocol/retry/audio/video error reporting into parity with `moq-ffi`, and drop the global lock around audio encoder creation, without taking risky or unnecessary C ABI breaks.

## Plan

Decided 2026-11-29 (maintainer, `/quest-plan` relitigation of [moq-dev/moq#9922](https://github.com/moq-dev/moq/pull/9922)):

- ✅ Keep `libmoq` additive-only before `moq-c` replaces it: drop the `moq_bandwidth_consumer_changed` callback parameter swap (which compiles silently and crashes old C code at runtime) and drop the `moq_session_request_reject` ABI break, keeping all five additive/bugfix items below (supersedes the 2026-11-28 decision to take all ABI breaks; rejected: dropping only the callback swap; keeping `#9922` as written).

Changes in `rs/libmoq`:

1. **Allow scale-less raw tracks without breaking `NULL` callers (`rs/libmoq/src/api.rs`):** keep `info == NULL` and a zeroed `moq_track_info` selecting `Timescale::MICRO` on both `moq_publish_track` and `moq_track_request_accept`, and allow creating scale-less raw tracks via `timescale_present == true` with `timescale == 0` (same struct layout, matching `moq_datagram_info`).
2. **Error & protocol parity (`rs/libmoq/src/error.rs`):**
   - Append the 4 missing `moq_protocol_kind` variants (`Unsupported` 29, `ControlTimeout` 30, `GroupTooLarge` 31, `Skip` 32).
   - Add `moq_retry` and `moq_error_retry` (mirroring `moq_ffi::moq_error_retry` and `moq_net::Error::retry`).
   - Unwrap `Net`/`Mux`/`Hang`/`TimeOverflow` (and wire `#[source]`) in `Error::Audio` and `Error::Video` so `Error::protocol()` extracts protocol codes from audio/video errors.
3. **Drop `State::lock()` before opening audio encoder (`rs/libmoq/src/audio.rs`):** mirror `moq_encode_video` (`rs/libmoq/src/video.rs`) so `moq_encode_audio` does not hold `State::lock()` while creating the audio encoder.

Public API: additive in `libmoq` (behavior change only on codec errors unwrapping lower-layer codes). Wire: none. Run `just test interop --all` after updating `libmoq`.
