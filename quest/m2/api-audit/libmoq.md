# [M] Fix libmoq C ABI callback order, scale-less tracks, and error parity before 0.22 freeze

## Goal

Before `libmoq` ships its final hand-written `0.22.0` release, its C ABI fixes the inverted callback parameter order on `moq_bandwidth_consumer_changed`, allows creating scale-less raw tracks, removes the `401 | 403` sentinel from `moq_session_request_reject`, and brings protocol/retry/audio/video error reporting into parity with `moq-ffi`.

## Plan

Decided 2026-11-28 (maintainer, `/quest-plan` of the pre-`0.22.0` API audit):

- ✅ Fix all `libmoq` ABI and error-reporting issues in `m2` before its final `0.22.0` cut (rejected: non-ABI bugs only; Drop).

Changes in `rs/libmoq` and `c/moq`:

1. **Fix callback parameter order (`rs/libmoq/src/bandwidth.rs`):** change `moq_bandwidth_consumer_changed(consumer, user_data, on_status)` to `(consumer, on_status, user_data)` to match every other `libmoq` callback function, and update `c/moq` headers/callers.
2. **Allow scale-less raw tracks without breaking `NULL` callers (`rs/libmoq/src/api.rs`):** keep `info == NULL` selecting `Timescale::MICRO` on both `moq_publish_track` and `moq_track_request_accept` so existing C/OBS callers passing `NULL` and writing microsecond timestamps do not silently break, and allow creating scale-less raw tracks explicitly via a non-`NULL` `info` struct (e.g. `timescale_present == false` or an explicit `unscaled` flag, applied consistently to both `moq_publish_track` and `moq_track_request_accept`).
3. **Remove `401 | 403` sentinel (`rs/libmoq/src/api.rs`):** replace `moq_session_request_reject(req, code)`'s special-casing of `401 | 403` into `SessionError::Unauthorized` with a typed reject reason or dedicated unauthorized reject function.
4. **Error & protocol parity (`rs/libmoq/src/error.rs`):**
   - Add the 4 missing `moq_protocol_kind` variants (`Unsupported`, `ControlTimeout`, `GroupTooLarge`, `Skip`).
   - Add `moq_error_retry` (mirroring `moq_ffi::moq_error_retry` and `moq_net::Error::retry`).
   - Unwrap `Net`/`Mux`/`Hang`/`TimeOverflow` (and wire `#[source]`) in `Error::Audio` and `Error::Video` so `Error::protocol()` extracts protocol codes from audio/video errors.
5. **Drop `State::lock()` before opening audio encoder (`rs/libmoq/src/audio.rs`):** mirror `moq_encode_video` (`rs/libmoq/src/video.rs`) so `moq_encode_audio` does not hold `State::lock()` while creating the audio encoder.
6. Update `c/moq/MIGRATE.md` to remove stale references to retired socket sessions and `moq_origin_producer_route_prefix` / `moq_route_requested` / `moq_route_instance_id`.

Public API: breaking in `libmoq` and `c/moq`. Wire: none. Run `just test interop --all` after updating `libmoq` and `c/moq`.
