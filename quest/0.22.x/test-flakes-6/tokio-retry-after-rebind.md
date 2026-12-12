# [S] moq-tokio: quic::driver::tests::retry_after_rebind flakes under a full run

## Goal

Find and fix why `moq-tokio`'s `quic::driver::tests::retry_after_rebind` can fail
within about 60 ms during a full run, well before its 5 s timeout, and add a regression check that fails before the fix.

## Plan

Seen twice on macOS (aarch64) in full runs while
[moq-dev/moq#11349](https://github.com/moq-dev/moq/pull/11349) ran `just ci`; it passes
alone. Both times it panicked within about 60 ms at
`rs/moq-tokio/src/quic/driver/tests.rs:977`, "the Retry token validates the redial":
the second `accept` returned an `Incoming` whose `validate_address()` was `None`.
That does not prove the client echoed a Retry token: a tokenless duplicate Initial
arriving after the Retry consumed the first incoming state also yields `None`, while
an invalid or expired token is answered with `INVALID_TOKEN` and no `Incoming`. First
record whether that Initial carried a token, then look at what the token's validation
reads that other tests running alongside can change (its clock or validity window, the
address it binds after `rebind`, or the token key). Reproduce by pinning the test to one core
(never by loading the host), fix the cause, keep the timeout, and add no retry.

Public API: none. Wire: none.
