# [S] The moq-uring close test counts only the streams it stopped

## Goal

`moq-uring`'s integration test `web::a_close_waits_for_the_peer_to_reset_its_streams` passes every
run of a loaded `just check`, fixed at its cause: either the close stops only the two streams the
test expects, or the test's `stop_sending` count excludes streams it does not own.

## Plan

Seen once, in a parallel `just check` on
[moq-dev/moq#10017](https://github.com/moq-dev/moq/pull/10017) (2026-11-30), which changes only
kuic's handshake probes and first-Initial accounting: `a QPACK or unclassified stream was stopped`,
`left: 6`, `right: 2` at `rs/moq-uring/tests/integration/web.rs` line 1353. It passed 6 of 6 runs
alone right after.

Reproduce first by slowing only the test (pin it to one core with `taskset`, or delay the peer's
resets), then read which four extra streams got STOP_SENDING: whether they are QPACK or control
streams the close should leave alone, or streams that opened after the count's snapshot.

Public API: none. Wire: none.

Decided 2026-11-30 (maintainer, /quest-run): ✅ keep this quest in m0 (rejected: m3, drop), because a `just check` flake can turn the merge queue red.
