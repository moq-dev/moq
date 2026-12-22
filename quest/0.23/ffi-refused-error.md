# [M] moq-ffi MoqError variants for refused connects and invalid local writes

## Goal

moq-ffi reports a connect failure that every later dial repeats as a new `MoqError::Refused { reason }`, which `MoqError::retry` answers `MoqRetry::Never`, so binding callers stop redialing a URL no enabled transport dials, a refused or pinned GOAWAY redirect, or an HTTP status the server settled on (such as `404`). `MoqError::Connect` keeps only the failures a later dial may get past. Credential refusals stay `Unauthorized` and `Forbidden`.

It also gives local write mistakes their own error in `moq-net` and `moq-ffi`, in the same breaking release so Rust `Error::stream()` / variant matches and binding exhaustive matches break once. A local write whose timestamp its track refuses becomes a dedicated `moq_net::Error` variant naming the newest start and `at_or_after` (mapped to `MoqError::Invalid { reason }`), and a repeated track name becomes `MoqError::Duplicate`. Today they read as `Protocol` / `Stream(TimestampMismatch)`, documented as the peer's code, and as `Internal: duplicate` or `Media`.

Non-goals: changing libmoq's `moq_error_retry` or `moq_tokio::Error::retry`, which already answer `Never` for these failures.

## Plan

Decided 2026-12-08 (maintainer, [moq-dev/moq#11003](https://github.com/moq-dev/moq/pull/11003#issuecomment-7493988586)): ✅ a new additive `MoqError::Refused { reason }` (rejected: a `retry` field on `MoqError::Connect`; mapping onto `Url` or `Config`).

Decided 2026-12-08 (maintainer, [moq-dev/moq#11003](https://github.com/moq-dev/moq/pull/11003#issuecomment-7524090830)): ✅ move `Refused` out of that PR into this `0.23` quest so nightly `just api-diff --deny` stays green (rejected: ship it in `0.22` and accept a red nightly until `0.23`). A new case on the published `MoqError` enum breaks exhaustive Kotlin `when`, Swift `switch`, and C++ visitor matches, which `sh/api-diff/breaks.awk` counts as a break.

Decided 2026-12-22 (maintainer, [#12934](https://github.com/moq-dev/moq/issues/12934)): ✅ keep plain appends strict with a clearer local error naming the newest start and `at_or_after`, and report local write and duplicate-track mistakes as dedicated `MoqError` variants in `0.23` (rejected: silent adjustment; shared group starts; keeping generic `Protocol` / `Internal` errors). Swapping `moq_net::Error::Stream(StreamError::TimestampMismatch)` for local writes lands here rather than in `0.22.x` so `0.22` callers matching the documented variant or `Error::stream()` do not break silently in a patch release.

Steps (the `Refused` implementation was reviewed on [moq-dev/moq#11003](https://github.com/moq-dev/moq/pull/11003) before it was moved out):
- `moq-net` local timestamp error: add one variant to the non-exhaustive `moq_net::Error` for a local write whose timestamp its track refuses, wrapping a non-exhaustive enum covering: a repeated or earlier start (carrying the refused start, newest start, and lowest accepted start), a timestamp on an untimed track, none on a timed track, and one the timescale cannot hold. Each message names the fix (`at_or_after` for colliding clock starts). Keep peer-sent `TIMESTAMP_MISMATCH` on ingest or reset as `Error::Stream(StreamError::TimestampMismatch)`, and keep `StreamError::from(&err)` mapping the new variant to `TimestampMismatch` so wire behavior and `retry()` stay unchanged. Document the variant swap in `rs/moq-net/MIGRATE.md` and `rs/moq-json/MIGRATE.md`. If `rs/libmoq` has not been deleted by [generated C](/quest/0.23/c/README.md) yet, map the new variant through `StreamError::from(&err)` in `rs/libmoq/src/error.rs`'s `protocol_of_net` with a test so C callers do not lose `MOQ_PROTOCOL_KIND_TIMESTAMP_MISMATCH`.
- `rs/moq-ffi/src/error.rs`: add `Refused { reason }`, `Invalid { reason }`, and `Duplicate` at the end of `MoqError`, documented clearly; narrow `Connect`'s doc to "this time; dialing again may succeed"; name `Refused`, `Invalid`, and `Duplicate` among the local non-retryable failures in `MoqError::retry`'s doc.
- `rs/moq-ffi/src/session.rs`: replace the `MoqError::Connect` fallback in `map_closed_error` with a `connect_failure(&moq_tokio::Error)` helper choosing `Refused` when `err.retry()` is `moq_net::Retry::Never` and `Connect` otherwise (no match on error variants), and use it in `rs/moq-ffi/src/server.rs`'s request accept too. Test that every moq-tokio connect failure keeps its `retry()` verdict through `map_closed_error`.
- `Invalid` and `Duplicate` mapping in `moq-ffi`:
  - Map `moq-net`'s new local timestamp error to `MoqError::Invalid { reason }` using its message, and raise `MoqError::Invalid` where `moq-ffi` itself refuses a local timestamp (such as `rs/moq-ffi/src/json.rs:635` and `rs/moq-ffi/src/consumer.rs:153`). A peer-sent `TIMESTAMP_MISMATCH` stays `Protocol`. Test both sides of that split, and update docs naming `MoqProtocolKind::TimestampMismatch` for local writes.
  - Raise `MoqError::Duplicate` at the local track/datagram/media/audio/video creation and reservation sites in `moq-ffi` (covering `broadcast.create_track` in `rs/moq-ffi/src/producer.rs:514` and `rs/moq-ffi/src/datagram.rs:62`, `broadcast.reserve_track` in `rs/moq-ffi/src/media.rs:1579`, plus `hang::Error::Duplicate` from `rs/moq-audio/src/encode/producer.rs:447,470` and `rs/moq-video/src/encode/producer.rs:249` and `moq_net::Error::Duplicate` from video encoder/capture/thumbnail creation) rather than in the blanket `From<moq_net::Error>` conversion, because `moq-net` also raises `Error::Duplicate` for a peer's repeated fill stream (`rs/moq-net/src/lite/subscriber.rs:608`) and `MoqTrackFill::accept` raises it for a repeated group (`rs/moq-ffi/src/producer.rs:818`, which stays distinct from a repeated track name). Test duplicate names across raw, datagram, media, audio, and video producers, and verify a peer's duplicate fill stream is not reported as `MoqError::Duplicate`.
  - Neither `Invalid` nor `Duplicate` is retryable, a shutdown, or an auth failure.
- Every retained binding: the same for `Invalid` and `Duplicate` as for `Refused` here: Go `ErrRefused`, `ErrInvalid`, and `ErrDuplicate` sentinels plus `TestErrorSentinels` and `TestRetryOf` cases; the Kotlin, Swift, Python, and Go docs naming them; downstream `moq-dev/obs` will update its `FailureCode` switch when moving to `0.23`.
- `rs/moq-ffi/CHANGELOG.md` and `MIGRATE.md` entries for exhaustive matches gaining these cases; run `just test interop --all`.

Public API: breaking for `moq-net` callers matching `Error::Stream(StreamError::TimestampMismatch)` or `Error::stream()` on refused local writes, and breaking for exhaustive matches on `moq-ffi`'s `MoqError` in every binding (lands in `phase = "breaking"`). Wire: none.

## Closes

- [#12934](https://github.com/moq-dev/moq/issues/12934)

## Related

- [Publish a helper that moves a clock timestamp past the newest group](/quest/0.22.x/append-at-or-after.md) - adds `at_or_after` in `0.22.x` without breaking `0.22` error matching
