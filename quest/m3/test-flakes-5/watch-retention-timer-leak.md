# [S] @moq/watch's retention test neither stalls nor leaks a timer into later tests

## Goal

`js/watch/src/retention.test.ts`'s "a long subscription through the player path leaves nothing behind" finishes its 2000-frame loop quickly under a loaded Gate. And a timed-out test leaves no host timer armed (such as the inner sleep in `Sync.sleep`, `js/watch/src/sync.ts`) that fails whichever tests run next.

## Plan

Imported 2026-12-03 (maintainer, `/quest-import`) as a child of `test-flakes-5`, from [moq-dev/moq#10468](https://github.com/moq-dev/moq/issues/10468). Kept in m3 rather than m0, overriding the questline's rule that a release-check flake goes to m0: the maintainer chose m3 in this triage, following their 2026-12-03 decision in [moq-dev/moq#10386](https://github.com/moq-dev/moq/pull/10386#issuecomment-7382273392) to cut 0.22.0 with this flake still open (rejected: m0). It timed out at 5000 ms in Nightly [47066307793](https://github.com/moq-dev/moq/actions/runs/47066307793)'s Gate (`a23ea8cc17`), and its leftover sleep then failed three later tests. Locally it takes about 0.3 s (60 of 60 passes pinned to one core).

Two fixes:
- The stall: a loop that normally finishes well under 1 s needing more than 5 s points at a wait on the host clock or a missed wake, not slowness. Find it (e.g. inject a delay in `sync.ts`'s sleep path) and drive it from the test's clock.
- The leak: make the player path's sleeps cancel when their owner closes, or have the suite install a fresh clock per test, so one test's failure stays its own.

Public API: none. Wire: none.

## Closes

- [#10468](https://github.com/moq-dev/moq/issues/10468)
