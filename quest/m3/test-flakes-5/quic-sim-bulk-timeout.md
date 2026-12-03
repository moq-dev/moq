# [S] moq-relay quic_sim bulk transfer test finishes well under 60 s under load

## Goal

`moq-relay`'s `quic_sim::concurrent_groups_carry_bulk_transfers_losslessly` (`rs/moq-relay/tests/integration/quic_sim.rs:445`) finishes well below nextest's 60 s `terminate-after` during a full workspace `just check` on macOS without weakening its paused-stream credit invariant or raising the timeout.

## Plan

Imported 2026-12-02 from [moq-dev/moq#10403](https://github.com/moq-dev/moq/issues/10403) (child of `test-flakes-5` per the repository flake rule).

The test runs on the simulator (`bulk(4, 64 * 1024, 1024 * 1024)`), takes 6.4 s alone, and hit nextest's 60 s `terminate-after` during a full `just check` (12,135 tests) on an M-series Mac (seen while checking [moq-dev/moq#10185](https://github.com/moq-dev/moq/pull/10185)). Prior speedup was [moq-dev/moq#9608](https://github.com/moq-dev/moq/pull/9608).

Guidance:

- Profile one solo run (without loading the host; e.g. pinned to one core) to see where the 6.4 s of debug CPU goes: spinning/excessive wakeups inside the sim, debug crypto/framing overhead, or more simulated bytes than needed to force all 4 sessions into paused-stream credit sharing.
- Fix any hot-path waste found in the simulator or transport first; if the transfer size itself is larger than needed to exercise the paused-slot invariant (past the two streams that pause when each holds its whole stream window), trim it only with proof that the old bug still fails against the trimmed test.

Public API: none. Wire: none.

The timeout was seen on macOS, but the test runs entirely on the simulator, so any host can profile and fix it.

## Closes

- [#10403](https://github.com/moq-dev/moq/issues/10403)
