# [M] moq-ffi MoqError variants for refused connects and invalid local writes

## Goal

moq-ffi reports a connect failure that every later dial repeats as a new `MoqError::Refused { reason }`, which `MoqError::retry` answers `MoqRetry::Never`, so binding callers stop redialing a URL no enabled transport dials, a refused or pinned GOAWAY redirect, or an HTTP status the server settled on (such as `404`). `MoqError::Connect` keeps only the failures a later dial may get past. Credential refusals stay `Unauthorized` and `Forbidden`.

It also reports the caller's own mistakes as such, in the same release so exhaustive matches break once. A write whose timestamp its track refuses becomes `MoqError::Invalid { reason }`, whose reason names the fix, and a repeated track name becomes `MoqError::Duplicate`. Today they read as `Protocol`, documented as the peer's code, and as `Internal: duplicate`.

Non-goals: changing libmoq's `moq_error_retry` or `moq_tokio::Error::retry`, which already answer `Never` for these failures.

## Plan

Decided 2026-12-08 (maintainer, [moq-dev/moq#11003](https://github.com/moq-dev/moq/pull/11003#issuecomment-7493988586)): ✅ a new additive `MoqError::Refused { reason }` (rejected: a `retry` field on `MoqError::Connect`; mapping onto `Url` or `Config`).

Decided 2026-12-08 (maintainer, [moq-dev/moq#11003](https://github.com/moq-dev/moq/pull/11003#issuecomment-7524090830)): ✅ move `Refused` out of that PR into this `0.23` quest so nightly `just api-diff --deny` stays green (rejected: ship it in `0.22` and accept a red nightly until `0.23`). A new case on the published `MoqError` enum breaks exhaustive Kotlin `when`, Swift `switch`, and C++ visitor matches, which `sh/api-diff/breaks.awk` counts as a break.

Steps (the full implementation was reviewed on [moq-dev/moq#11003](https://github.com/moq-dev/moq/pull/11003) before it was moved out):
- `rs/moq-ffi/src/error.rs`: add `Refused { reason }` at the end of `MoqError`, documented as a refusal every later dial repeats; narrow `Connect`'s doc to "this time; dialing again may succeed"; name `Refused` among the local failures in `MoqError::retry`'s doc.
- `rs/moq-ffi/src/session.rs`: replace the `MoqError::Connect` fallback in `map_closed_error` with a `connect_failure(&moq_tokio::Error)` helper choosing `Refused` when `err.retry()` is `moq_net::Retry::Never` and `Connect` otherwise (no match on error variants), and use it in `rs/moq-ffi/src/server.rs`'s request accept too. Test that every moq-tokio connect failure keeps its `retry()` verdict through `map_closed_error`.
- `Invalid` and `Duplicate`: map `moq_net::Error::Duplicate`, and the local timestamp error [append-at-or-after](/quest/0.22.x/append-at-or-after.md) adds, whose message becomes the reason. Raise the same error where moq-ffi itself refuses a timestamp, such as `rs/moq-ffi/src/json.rs`. Neither is retryable, a shutdown, or an auth failure. A `TIMESTAMP_MISMATCH` a peer sent stays `Protocol`. Test both sides of that split, and update the docs that name `MoqProtocolKind::TimestampMismatch` for local writes.
- Every retained binding: the same for `Invalid` and `Duplicate` as for `Refused` here: Go `ErrRefused` sentinel plus `TestErrorSentinels` and `TestRetryOf` cases; the Kotlin, Swift, Python, and Go connect docs naming it; the OBS dock's `FailureCode` (`cpp/obs/src/moq-output.cpp`) mapping `moq::Error::kRefused` to `MoQError::Code::Connect` like `kConnect`.
- `rs/moq-ffi/CHANGELOG.md` and `MIGRATE.md` entries for exhaustive matches gaining these cases; run `just test interop --all`.

Public API: breaking for exhaustive matches on moq-ffi's `MoqError` in every binding (lands in `phase = "breaking"`). Wire: none.

## Closes

- [#12934](https://github.com/moq-dev/moq/issues/12934)

## Related

- [Publish a helper that moves a clock timestamp past the newest group](/quest/0.22.x/append-at-or-after.md) - adds the `moq-net` error this maps to `Invalid`
