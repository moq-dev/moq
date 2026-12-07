# [S] End moq-ffi fill loops with None on normal broadcast close

## Goal

Make `MoqTrackRequests::requested_fill` return `Ok(None)` when ended by a normal `broadcast.close()`, keeping `Err(Cancelled)` only for an explicit `cancel()`, so language binding fill loops end cleanly on shutdown matching `MoqBroadcastRequests::requested_track` and `libmoq`.

## Plan

- Raised in review of [moq-dev/moq#10616](https://github.com/moq-dev/moq/pull/10616).
- Give `MoqTrackRequests` a closed signal (like `libmoq`'s `ended` consumer) so `requested_fill` returns `Ok(None)` on broadcast close instead of racing `Err(Cancelled)` vs `Ok(None)`.
- Update tests and the Go, Python, Swift, Kotlin, Dart, and C++ wrapper docs that currently state `"Cancelled or None"`.

## Closes

- [#10728](https://github.com/moq-dev/moq/issues/10728)
