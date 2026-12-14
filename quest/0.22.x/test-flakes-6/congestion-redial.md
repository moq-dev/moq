# [S] Make the client congestion redial test reliable

## Goal

`congestion::client_congestion_survives_reconnects` reliably observes a second
dial using the selected controller during a macOS workspace run.

## Plan

Found in [moq-dev/moq#11725](https://github.com/moq-dev/moq/pull/11725).
On 2026-12-14, macOS arm64 `just check` failed after 10.064 s at
`rs/moq-tokio/tests/integration/congestion.rs:152` with `redial timed out`.
The Linux arm64 CI run passed the same test in 0.055 s.

Reproduce with the real loopback fixture. Check whether aborting the first
server session as soon as `Request::ok` returns can beat delivery of the SETUP
answer. The test holds the client dial without awaiting establishment. If
that race explains the failure, await establishment before aborting and
verify the controller is rebuilt on redial. Otherwise trace the disconnect
and dial events to the missing transition. Keep the existing watchdog
and controller assertions.
