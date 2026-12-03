# [M] Non-breaking Rust and FFI fixes from the pre-0.22 API audit

## Goal

Fix the non-breaking correctness, validation, and leak bugs uncovered by the pre-`0.22.0` API audit across `moq-msf`, `moq-ffi`, `cpp/moq`, `moq-mux`, `moq-audio`, `hang`, `moq-archive`, `moq-auth`, and `moq-json` without blocking the `0.22.0` cut.

## Plan

Decided 2026-11-28 (maintainer, `/quest-plan` of the pre-`0.22.0` API audit): ✅ keep breaking API changes in `m2/api-audit` and place non-breaking bug and validation fixes in `m3` (rejected: bundling non-breaking fixes into `m2`; dropping non-breaking fixes).

Items:

1. **`rs/moq-msf/src/lib.rs`:** replace the `#[cfg(debug_assertions)]` `panic!` on reserved root-key collision in `Catalog::serialize` (which silently emits duplicate JSON keys in release builds) with a runtime `serde::ser::Error` in all builds (matching `rs/hang/src/catalog/root.rs`).
2. **`rs/moq-audio` & `rs/libmoq`:** handle corrupt input audio packets at the shared decoder's input-packet boundary (rather than matching `Error::Decode` in `moq-ffi`, which would also swallow loss-concealment failures) and remove `rs/libmoq/src/audio.rs`'s ad-hoc `Error::Decode` match.
3. **`cpp/moq/include/moq/moq.hpp`:** fix `Awaiter::~Awaiter()` so `state_->continuation` is always cleared once same-thread resumption completes, preventing a `shared_ptr<State>` reference-cycle leak on every suspended `co_await`.
4. **`rs/moq-mux/src/sync.rs`:** fix `sync::Producer` storing a fixed 3-element `parts: [Part; KINDS]` array that silently clobbers an earlier track when a second track of the same `Kind` is added.
5. **`rs/moq-mux` and `rs/moq-json` guard and lock consistency:** align `Guard::drop` behavior on panic unwind and publish failure across `moq_json::snapshot::Guard`, `moq_mux::catalog::Guard`, and `moq_mux::container::Guard` (do not publish half-mutated catalogs while unwinding), and align mutex-poisoning handling across `moq_json::{snapshot,stream,window}`.
6. **`rs/moq-audio/src/encode/encoder.rs`:** report `Error::Misaligned { got, expected }` in samples (matching `Format::from_interleaved_f32`) instead of bytes.
7. **`rs/hang/src/catalog/{video/projection.rs,audio/layout.rs}`:** run `.check()` during `Projection::serialize` and `AudioConfig::serialize` so catalogs that `Deserialize` rejects cannot be serialized.
8. **`rs/moq-archive/src/producer/mod.rs`:** do not silently return `Ok(())` when `TRACKS` fails with `NotFound`.
9. **`rs/moq-auth/src/grant.rs` & `key.rs`:** validate `Grant::root` and `Grant::mounts` inside `Grant::validate`, and reject empty `key_ops: []` in `Jwk::operations` (matching `js/auth`).
10. **Additive trait & API parity moved out of `m2`:** `FromStr`/`as_str` on `moq_auth::{KeyId, TokenId}`, `with_not_before` + `PartialEq, Eq` on `moq_auth::Claims`, `Debug` derives on `moq_auth::KeySet`, `moq_stats::produce::Config`, `moq_video::{decode::Read, Frame, convert::Rgba}`, `Display`/`FromStr` on `moq_video::encode::Codec`, `Deserialize` on `hang::health::{Health, Rendition, Connection, Evidence}`, and exposing `moq_stats::consume::Consumer::bucket` publicly.
11. **`rs/libmoq/src/video.rs` (added 2026-11-29, from the libmoq API audit PR's review):** `moq_track_request_encode_video` accepts the request outside the global lock, so a `moq_publish_close` racing it can finish while the subscriber still waits, then the encoder fails on the closed catalog and rejects it with `NotFound` instead of `Unroutable`. Open the encoder outside the lock, then accept and register the track under it, or reject with `Unroutable` when the close won. `moq_encode_video` opens its encoder outside the lock too, so a track created there can become visible before a racing close and only then be aborted with `Unroutable` when it joins the closed broadcast's children. `moq_encode_audio` and `moq_track_request_encode_audio` avoid both races by holding the lock while their encoder opens, which blocks every other libmoq call meanwhile. Split the codec open from publishing the track in `moq_video::encode::Producer` and `moq_audio::encode::Producer`, so all four entry points (`moq_encode_video`, `moq_track_request_encode_video`, `moq_encode_audio`, `moq_track_request_encode_audio`) open the codec outside the lock and publish and register under it.
12. **Connect retry verdicts (`rs/moq-tokio`, `rs/moq-ffi`, `rs/libmoq`; added 2026-11-29, from the libmoq API audit PR's review):** `moq_error_retry` and moq-ffi's `MoqRetry` answer `Same` for every connect failure, including a URL the client's transports cannot dial (moq-tokio's private `Verdict::Unusable`, such as `wss://` with WebSocket disabled) and a refused or pinned GOAWAY redirect (`RefusedRedirect`, `PinnedRedirect`). Expose a retry verdict on `moq_tokio::Error` so both bindings answer `Never` there without matching on error variants.
13. **UniFFI stream error `NOT_SUPPORTED` (`rs/moq-ffi/src/error.rs`, `go/wrapper/types.go`; folded 2026-12-02 from [moq-dev/moq#10209](https://github.com/moq-dev/moq/issues/10209)):** map `moq_net::StreamError::NotSupported => MoqProtocolKind::Unsupported` (`0x30`) in `stream_kind` (matching `session_kind` and `rs/libmoq/src/error.rs`), update the `Unsupported` scope descriptions in `rs/moq-ffi/src/error.rs` and `go/wrapper/types.go` so they reflect both session and stream scopes instead of session-only, and replace the three-code stream-error test with an exhaustive check of all registered stream error names, scope, and numeric codes while preserving raw unknown codes and keeping graceful `SESSION_CLOSED` (`0x03`) as an explicit exception that returns `MoqError::Closed` (recognized by `is_shutdown()`). The JS half (`StreamCode.WrongSize = 0x37`) lives in [api-audit-js-fixes](/quest/m3/api-audit-js-fixes.md).

Public API: additive only (trait impls and `moq_stats::consume::Consumer::bucket`). Wire: none. Add unit tests covering each fix.

## Required

- [Non-breaking JS fixes from the pre-0.22 API audit](/quest/m3/api-audit-js-fixes.md) - lands the JS half (`StreamCode.WrongSize`) before this quest closes [moq-dev/moq#10209](https://github.com/moq-dev/moq/issues/10209)

## Closes

- [#10209](https://github.com/moq-dev/moq/issues/10209)
