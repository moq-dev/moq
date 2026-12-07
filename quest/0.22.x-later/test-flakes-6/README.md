# Quarantined tests hold up under load

## Goal

Tests that pass alone but fail under a loaded `just check`, or intermittently
in CI or interop, pass reliably, each fixed at its cause, never by raising a
timeout or adding a retry.

## Plan

Continues the test flakes epics (following
[test-flakes-5](https://github.com/moq-dev/moq/blob/bd9dc30c4d889a4a062d51df73f9d1654d049135/quest/m3/test-flakes-5/README.md),
closed 2026-12-05). Decided 2026-11-15 (maintainer): a new flake joins the open
epic; once it completes, the next flake opens a fresh one. One child per flake,
grouping only those that share a fixture. Open
[moq-dev/moq#10909](https://github.com/moq-dev/moq/pull/10909) also created a
legacy `quest/m3/test-flakes-6/` before the switch to version-named milestones;
whichever PR lands second merges its children into this single
`quest/0.22.x-later/test-flakes-6/` epic.

Routing follows [questline](/quest/README.md): a flake a release check or a
Nightly batch finds in a suite the release checks run is filed in `0-urgent`;
every other flake (including local runs, `main`'s merge queue, or signal-only
suites) joins this open epic, except Interop flakes which go to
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
