# [S] moq-tokio: quic::driver::tests::retry_after_rebind flakes under a full run

## Goal

Find and fix why `moq-tokio`'s `quic::driver::tests::retry_after_rebind` can fail
within about 50 ms during a full `just rs test -p moq-tokio`, well before its 5 s
timeout, and add a regression check that fails before the fix.

## Plan

Seen once on macOS (aarch64) while
[moq-dev/moq#11321](https://github.com/moq-dev/moq/issues/11321)'s PR ran the crate's
suite; it passed alone and on the next full run. The early failure points at an
assertion or `unwrap` rather than the timeout: the first `accept` returning an
already-validated `Incoming`, or an error from `dial`, `accept`, or `rebind` while
other tests share loopback. Reproduce by pinning the test to one core (never by
loading the host), capture which line panics, and fix the cause. Keep the timeout
and add no retry.

Public API: none. Wire: none.
