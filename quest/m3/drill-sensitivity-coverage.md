# [S] Every drill fails under a mutation of the recovery it guards

## Goal

`just test drill-sensitivity` proves each relay drill watches something. Every
drill fails when a mutation removes the recovery it guards. A drill that no
mutation can fail is rescoped or deleted.

## Plan

Found by [moq-dev/moq#9982](https://github.com/moq-dev/moq/pull/9982), which
retargeted the cluster drill's mutation to `fills-never-asked`. One gap
remains, plus one drill no mutation targets:

- `bursts_cross_a_transport_peer::loopback` passes in about 0.1 s under both
  the old `fetch-never-sent` and its replacement `fills-never-asked`, including
  after `fills-never-asked` also removed `Recovery`. Find which recovery path its skipped
  groups take, then add a mutation that removes that path. If they take none,
  narrow the drill to what it does exercise.
- `lite_subscriber_max_age_skips_bufferbloat` (`test/drill/README.md`) has no
  mutation, so `just test drill-sensitivity` never grades it. Add one that
  removes the skip it guards, or rescope the drill.

Decided 2026-11-30 (maintainer, /quest-plan): ✅ m3 (rejected: m0, Drop),
because this is test coverage that does not block the 0.22.0 cut.
