# [S] Let the moq-gst redial tests skip real reconnect backoff

## Goal

`moq-gst`'s `source::imp::session_tests::relay_loss_reconnects_after_refused_redials` (about 7 s) and `a_refused_redial_keeps_redialing_after_playback` (about 3.5 s) finish in well under a second while still proving that the elements keep redialing through refusals.

## Plan

Found by [moq-dev/moq#11304](https://github.com/moq-dev/moq/pull/11304)'s audit of the 2-5 s tests: both tests wait for several refused redials, and each redial sits out `moq_tokio::connect::Backoff`'s real delay, which the elements expose no way to shorten. The `moq` CLI already has `--connect-backoff-*`; the elements' connect properties (`rs/moq-gst/src/connection.rs`) stop at version, WebSocket, TLS, and idle timeout.

## Waiting

- Maintainer: How should the redial tests shorten the backoff?
  - Add `connect-backoff-*` element properties mirroring the CLI's flags, and set short ones in the tests (Recommended) - users get the same control the CLI has, and the API names stay mirrored
  - Keep it test-only, through a `#[cfg(test)]` override of the resolved connect config - no public API, but the elements stay less configurable than the CLI

## Related

- [Decide how far to optimize the CPU-bound exhaustive Rust tests](/quest/0.22.0/dev-cpu/fast-slow-tests.md) - the audit that found it
