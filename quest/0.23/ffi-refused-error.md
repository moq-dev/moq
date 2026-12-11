# [S] moq-ffi MoqError::Refused for connect failures no retry fixes

## Goal

moq-ffi reports a connect failure that every later dial repeats as a new `MoqError::Refused { reason }`, which `MoqError::retry` answers `MoqRetry::Never`, so binding callers stop redialing a URL no enabled transport dials, a refused or pinned GOAWAY redirect, or an HTTP status the server settled on (such as `404`). `MoqError::Connect` keeps only the failures a later dial may get past. Credential refusals stay `Unauthorized` and `Forbidden`.

Non-goals: changing libmoq's `moq_error_retry` or `moq_tokio::Error::retry`, which already answer `Never` for these failures.

## Plan

Decided 2026-12-08 (maintainer, [moq-dev/moq#11003](https://github.com/moq-dev/moq/pull/11003#issuecomment-7493988586)): ✅ a new additive `MoqError::Refused { reason }` (rejected: a `retry` field on `MoqError::Connect`; mapping onto `Url` or `Config`).

Decided 2026-12-08 (maintainer, [moq-dev/moq#11003](https://github.com/moq-dev/moq/pull/11003#issuecomment-7524090830)): ✅ move `Refused` out of that PR into this `0.23` quest so nightly `just api-diff --deny` stays green (rejected: ship it in `0.22` and accept a red nightly until `0.23`). A new case on the published `MoqError` enum breaks exhaustive Kotlin `when`, Swift `switch`, and C++ visitor matches, which `sh/api-diff/breaks.awk` counts as a break.

Steps (the full implementation was reviewed on [moq-dev/moq#11003](https://github.com/moq-dev/moq/pull/11003) before it was moved out):
- `rs/moq-ffi/src/error.rs`: add `Refused { reason }` at the end of `MoqError`, documented as a refusal every later dial repeats; narrow `Connect`'s doc to "this time; dialing again may succeed"; name `Refused` among the local failures in `MoqError::retry`'s doc.
- `rs/moq-ffi/src/session.rs`: replace the `MoqError::Connect` fallback in `map_closed_error` with a `connect_failure(&moq_tokio::Error)` helper choosing `Refused` when `err.retry()` is `moq_net::Retry::Never` and `Connect` otherwise (no match on error variants), and use it in `rs/moq-ffi/src/server.rs`'s request accept too. Test that every moq-tokio connect failure keeps its `retry()` verdict through `map_closed_error`.
- Every retained binding: Go `ErrRefused` sentinel plus `TestErrorSentinels` and `TestRetryOf` cases; Dart `RefusedMoqException` export (if `dart/` still exists, see [delete-dart](/quest/0.22.0/delete-dart.md)); the Kotlin, Swift, Python, Dart, and Go connect docs naming it; the OBS dock's `FailureCode` (`cpp/obs/src/moq-output.cpp`) mapping `moq::Error::kRefused` to `MoQError::Code::Connect` like `kConnect`.
- `rs/moq-ffi/CHANGELOG.md` and `MIGRATE.md` entries for exhaustive matches gaining a case; run `just test interop --all`.

Public API: breaking for exhaustive matches on moq-ffi's `MoqError` in every binding (lands in `phase = "breaking"`). Wire: none.
