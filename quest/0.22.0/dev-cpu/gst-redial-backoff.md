# [S] Let the moq-gst redial tests skip real reconnect backoff

## Goal

`moq-gst`'s `source::imp::session_tests::relay_loss_reconnects_after_refused_redials` (about 7 s) and `a_refused_redial_keeps_redialing_after_playback` (about 3.5 s) finish in well under a second while still proving that the elements keep redialing through refusals.

## Plan

Found by [moq-dev/moq#11304](https://github.com/moq-dev/moq/pull/11304)'s audit of the 2-5 s tests: both tests first block one second so their sessions clear `Backoff::healthy` (`rs/moq-gst/src/source/imp.rs`, the `block(Duration::from_secs(1))` calls), then wait for several refused redials, each sitting out `moq_tokio::connect::Backoff`'s real delay. The elements expose neither: their connect properties (`rs/moq-gst/src/connection.rs`) stop at version, WebSocket, TLS, and idle timeout. The `moq` CLI's `--connect-backoff-*` flags cover the delays but not `healthy`, which `rs/moq-tokio/src/connection.rs` marks "set by the embedding binary, not configured".

## Waiting

- Maintainer: How should the redial tests shorten the healthy bar and the redial delays?
  - A `#[cfg(test)]` override of the resolved connect config that sets short `healthy`, `initial`, and `max` backoffs (Recommended) - reaches sub-second with no public API, and keeps `healthy` unconfigurable as `moq-tokio` intends
  - `connect-backoff-*` element properties mirroring the CLI's flags, plus the test-only override for `healthy` - users get the CLI's control too, at the cost of new element API and two mechanisms

## Related

- [Decide how far to optimize the CPU-bound exhaustive Rust tests](/quest/0.22.0/dev-cpu/fast-slow-tests.md) - the audit that found it
