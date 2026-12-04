# [L] Delete track and datagram producer abort(err); rely on Drop and JS close()

## Goal

Remove `abort(err)` from accepted stream and datagram track producers across Rust `moq-net` (`track::Producer::abort`, `track::Finished::abort`, `track::AbortHandle`, `track::Producer::abandon`, `datagram::Producer::abort`), JS `@moq/net`, `moq-ffi`, `libmoq`, all six language wrappers (Go, Python, Swift, Kotlin, Dart, C++), and all workspace wrapper/gateway crates, so stopping an accepted track without `finish()` is strictly ephemeral (`Drop` in Rust, error-less `close()` in JS and bindings), matching `broadcast::Producer::close()` and `group::Producer::abort()`. Keep error codes on `Request::reject(err)` (pre-accept refusals), `Session::abort(err)`, and crate-private `moq-net` session/relay/auth wire resets (`RESET_STREAM`).

Non-goals: changing `moq-lite-07` on the wire (already finalized without `SUBSCRIBE_END.Error Code` in [moq-dev/moq#10492](https://github.com/moq-dev/moq/pull/10492)), changing `moq-archive`'s `.end` format (folded into [moq-dev/moq#10492](https://github.com/moq-dev/moq/pull/10492)), or retaining dropped/finished tracks in `broadcast.tracks` for late `FETCH` (handled post-cut in [non-live-track-retention](/quest/m3/non-live-track-retention.md)).

## Plan

Decided 2026-12-04 (maintainer, `/quest-plan` on track abort semantics before `0.22.0`):
- ✅ **Pole A (ephemeral `Drop` / `close()`), pre-`0.22.0` (`m2` cut blocker):** delete `abort(err)` on accepted track producers before `0.22.0` freezes the public API, rather than shipping an unused error parameter and breaking ~15 crates and every binding again in `0.23`. Zero non-test callers across the workspace pass a meaningful track abort error code (every caller passes `StreamError::Cancel` or `Error::Transport(string)`, whose string never crosses the wire). Rejected: deferring API removal to `0.23` (`m3`); **Pole B (making `abort(err)` and `abort_at` terminal as an errored end with `SUBSCRIBE_END(Group, Error Code)` and reverting [moq-dev/moq#10492](https://github.com/moq-dev/moq/pull/10492) pre-`0.22.0`)**, which still has to support ephemeral drops on publisher crash (3 states instead of 2) and adds relay error-reconciliation complexity for zero production originators.
- ✅ **Delete `datagram::Producer::abort(err)` too** (keeping `datagram::Request::reject(err)`), so Broadcast, Track, Datagram, Group, and Frame producers are 100% consistent and error-less (rejected: tracks only, leaving datagram producers asymmetric).
- ✅ **Strictly `Drop`-only in Rust:** delete `track::AbortHandle`, `track::Producer::abort_handle`, `track::Producer::abandon`, and add no `track::Producer::close()` (rejected: keeping an error-less `close(&self)` / `CloseHandle` and `abandon()`). JS and binding handles keep error-less `close()` / free because they lack deterministic Rust `Drop`.
- ⚠️ **Caveat: `track::Producer` is `Clone`.** With `Drop`-only, a track ends only when its last clone drops: any clone held by a task (encoder worker, import loop, gateway session) keeps the track open, and nothing can force-stop it the way `track::AbortHandle` did. Every implementation must make sure each holder releases its clone on teardown (the `moq-ffi` video encoder worker rework below is the known case); audit each removed `abort`/`abort_handle` caller for clones that outlive it.

Implementation notes:
- **Rust `moq-net` (`rs/moq-net/src/model/{track,datagram}.rs`):**
  - Delete public `track::Producer::abort`, `track::Finished::abort`, `track::Producer::abort_handle`, `track::AbortHandle`, `track::Producer::abandon`, and `datagram::Producer::abort`.
  - Keep crate-private abort/refuse paths (`TrackState::abort`, `Producer::refuse`, `Producer::abort_unwanted`, `datagram::Producer` crate-private abort) for sessions, relays, `origin`/`front`, and `Request::reject(err)`, so wire resets (`Unauthorized`, `MalformedTrack`, `ProtocolViolation`, `GoingAway`, `SessionClosed`, `Unroutable`, `Cancel`) keep working unchanged.
  - Keep `track::Request::reject(err)` and `datagram::Request::reject(err)` unchanged.
- **JS `@moq/net` (`js/net/src/{track,datagram}.ts`):**
  - Delete public `Producer.abort(error)` and `Finished.abort(error)` on both stream tracks and datagram tracks; keep error-less `close()` (which ends cleanly if finished, or closes without finish otherwise). Keep internal session/relay abort hooks and `Request.reject(error)`.
- **`moq-ffi`, `libmoq`, and all six binding wrappers (Go, Python, Swift, Kotlin, Dart, C++):**
  - Delete `MoqTrackProducer::abort(error_code)`, `MoqDatagramsProducer::abort(error_code)`, `moq_publish_track_abort`, `moq_publish_datagrams_abort`, and their wrapper methods; closing/dropping the handle without `finish()` is the ephemeral stop.
  - Keep `Request::reject(error_code)` / `moq_track_request_abort` / `moq_datagram_request_abort` for pre-accept refusals, and keep `Session::abort(error_code)`.
  - Rework `rs/moq-ffi/src/video.rs` (the only caller of `track::AbortHandle`) so broadcast close drops/stops the encoder worker and releases its `track::Producer` instead of calling `abort_handle()`.
  - Rework `moq-ffi` and `libmoq` broadcast-close child teardown (`rs/moq-ffi/src/producer.rs`, `rs/libmoq/src/publish.rs`) to drop child track/datagram producers instead of calling public `abort(Error::Unroutable)`.
- **Rust media/gateway callers:**
  - Remove public `.abort(err)` on accepted track/container/import producers in `moq-mux`, `moq-json`, `moq-audio`, `moq-video`, `moq-hls`, `moq-rtmp`, `moq-rtsp`, `moq-srt`, `moq-webrtc`, `moq-stats`, `moq-transcode`, `moq-e2ee`, `moq-cli`, and `moq-gst`, relying on dropping the producer (preserving `moq-audio`'s `Publish` enum so a terminal capture failure drops its `moq-mux` producer and releases the catalog rendition, and updating `moq-json` `window`/`stream` producers where `abandon()` was called).
  - Run `just test interop --all` because `moq-ffi`, `libmoq`, and JS change, and document the breaking removal in the PR `## Impact` section and updated `doc/lib/` guides. The migration note covers:
    - A track now ends only when its last `track::Producer` clone drops; release every clone (including ones moved into spawned tasks) on teardown, since there is no force-stop handle anymore.
    - Binding users that passed their own codes to `moq_publish_track_abort(track, error_code)` / `moq-ffi` `abort(error_code)` should refuse with `Request::reject(code)` before accepting instead.

Public API: breaking removal (no force-stop remains; every `track::Producer` clone must drop for the track to end) across Rust `moq-net` / wrappers, JS `@moq/net`, `moq-ffi`, `libmoq`, and all six language bindings. Wire: none (`moq-lite-07` already dropped `SUBSCRIBE_END.Error Code` in [moq-dev/moq#10492](https://github.com/moq-dev/moq/pull/10492)).

## Waiting

- moq-dev/moq: [moq-dev/moq#10492](https://github.com/moq-dev/moq/pull/10492) merges, deleting `fail` and `SUBSCRIBE_END`'s error code first. Check the PR's state.

## Related

- [Keep non-live tracks lookup-able in their broadcast](/quest/m3/non-live-track-retention.md) - post-cut `m3` retention so dropped and dropped-`Finished` tracks remain fetchable while cached or while `Requests` lives
