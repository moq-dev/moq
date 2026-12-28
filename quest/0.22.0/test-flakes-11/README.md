# [M] Quarantined tests hold up under load

## Goal

Tests that pass alone but fail under a loaded `just check`, or intermittently
in CI or interop, pass reliably, each fixed at its cause, never by raising a
timeout or adding a retry.

## Plan

Continues the finished test flakes epic
([test-flakes-10](https://github.com/moq-dev/moq/blob/c67f464a0ea383666f8be02e7f7549f76bf8cfca/quest/0.22.0/test-flakes-10/README.md),
closed 2026-12-28 by [moq-dev/moq#14758](https://github.com/moq-dev/moq/pull/14758)
with no children left; see its history for earlier rounds).
Decided 2026-11-15 (maintainer): a new flake joins this epic while it is open;
once it completes, the next flake opens a fresh one. One child per flake,
grouping only those that share a fixture.

Where a new flake goes (this epic or `0`) follows the routing rule in
the [questline](/quest/README.md); this epic does not restate it.

The [JS history-after-live fix](https://github.com/moq-dev/moq/pull/14854)
drives the manual clock once per drain and uses `fixture()` to release readers
and relay sessions even when Bun times out a suspended test.

The [CLI testsrc relay test](https://github.com/moq-dev/moq/pull/14860)
advances a manual clock only after the encoders and file writer have processed
the media due at each step. A paused clock alone can outrun the codec threads.

Rules every child keeps:

- Prefer a paused clock over wall time, or assert on an event instead of a
  deadline. If a test is slow under load because the code under test is slow,
  fix that.
- Where real sockets fight the paused clock, drive the timers with a
  `kio::clock::Manual` clock or the sim, or move the test off real sockets.
- Where the code jitters its timers with `rand`, wait out the jitter's whole
  window, not a count of small steps.
- Reproduce before fixing (never by loading the host CPU); if the flake no
  longer reproduces on `main`, find the PR that fixed it and delete the child.

Public API: none. Wire: none.
