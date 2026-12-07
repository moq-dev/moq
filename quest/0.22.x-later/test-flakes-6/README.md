# Quarantined tests hold up under load

## Goal

Tests that pass alone but fail under a loaded `just check`, or intermittently
in CI or interop, pass reliably, each fixed at its cause, never by raising a
timeout or adding a retry.

## Plan

Continues the finished test flakes epic
([test-flakes-5](https://github.com/moq-dev/moq/blob/bd9dc30c4d889a4a062d51df73f9d1654d049135/quest/m3/test-flakes-5/README.md),
closed 2026-12-05 with no children left; see its history for earlier rounds).
Decided 2026-11-15 (maintainer): a new flake joins this epic while it is open;
once it completes, the next flake opens a fresh one. One child per flake,
grouping only those that share a fixture.

Decided 2026-12-06 (maintainer, `quest/README.md`): ✅ a flake that is not in a
suite the release checks run joins this epic in the active patch milestone's
`-later` wave; a flake in one is filed in `0-urgent` instead
([questline](/quest/README.md)), and an Interop flake goes to
[interop green](/quest/m3/interop-green/README.md).

Rules every child keeps:

- Prefer a paused clock over wall time, or assert on an event instead of a
  deadline. If a test is slow under load because the code under test is slow,
  fix that.
- Where real sockets fight the paused clock, drive the timers with a
  `kio::clock::Manual` clock or the sim, or move the test off real sockets.
- Where the code jitters its timers with `rand`, wait out the jitter's whole
  window, not a count of small steps.
- Reproduce before fixing; if the flake no longer reproduces on `main`, find
  the PR that fixed it and delete the child.

Public API: none. Wire: none.
