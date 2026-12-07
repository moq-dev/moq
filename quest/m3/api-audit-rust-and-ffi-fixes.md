# [S] moq-ffi connect retry verdicts

## Goal

Make moq-ffi's `MoqRetry` (`moq_error_retry`) answer `Never` for a connect failure that repeats on every attempt, matching `moq_tokio::Error::retry` and libmoq's `moq_error_retry`, without matching on error variants.

## Plan

Left over from the pre-`0.22.0` API audit's non-breaking fixes ([moq-dev/moq#11003](https://github.com/moq-dev/moq/pull/11003)), which added `moq_tokio::Error::retry()` and made libmoq answer from it. moq-ffi still flattens every such failure into `MoqError::Connect { reason }` (in `map_closed_error`, `rs/moq-ffi/src/session.rs`, and the server accept in `rs/moq-ffi/src/server.rs`), and `MoqError::retry` answers `Same` for it. A URL none of the client's transports dials (moq-tokio's `Error::NoBackend` from `Client::dial`, such as `wss://` with WebSocket disabled), a refused or pinned GOAWAY redirect (`RefusedRedirect`, `PinnedRedirect`), and an HTTP status the server settled on (such as `404`) should answer `Never`.

`MoqError` has no variant that carries that verdict, so the binding shape needs a decision first. Once settled, map each moq-tokio error whose `retry()` is `Never` (and that is no auth rejection, which keeps `Unauthorized` / `Forbidden`) to the chosen shape, update `MoqError::retry`, the `MoqRetry` and `moq_error_retry` docs, and every binding wrapper and doc that lists `MoqError` cases (Go, Dart, C++, Python, Kotlin, Swift), and add a test beside `retry_agrees_with_moq_net` in `rs/moq-ffi/src/error.rs`. Run `just test interop --all`.

## Waiting

- Maintainer: How should a moq-ffi binding see a connect failure that never works on retry (a URL no transport dials, a refused GOAWAY redirect, a settled HTTP status), given `MoqError::Connect { reason }` carries no retry verdict?
  - Add a `MoqError::Refused { reason }` variant (Recommended) - additive in Rust (`MoqError` is `#[non_exhaustive]`) and in every binding's error type, as earlier variants such as `OutOfRange` were; an exhaustive Swift or Kotlin switch gains a case to handle
  - Add a `retry: MoqRetry` field to `MoqError::Connect` - one variant per cause, but changes the variant's shape in every binding, so it waits for `phase = "api"`
  - Map them onto existing variants (`Url` for an undialable scheme, `Config` otherwise) - no new API, but reports a refused redirect or a `404` as a URL or configuration error
