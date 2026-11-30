# [S] Every drill fails under a mutation of the recovery it guards

## Goal

`just test drill-sensitivity` proves each relay drill watches something. Every
drill fails when a mutation removes the recovery it guards. A drill that no
mutation can fail is rescoped or deleted. `Recovery` for stale or
already-accounted groups gets a mutation that some drill catches.

## Plan

Found by [moq-dev/moq#9982](https://github.com/moq-dev/moq/pull/9982), which
retargeted the cluster drill's mutation to `fills-never-asked`. Two gaps
remain:

- `bursts_cross_a_transport_peer::loopback` passes in about 0.1 s under both
  `fetch-never-sent` and `fills-never-asked`. Find which recovery path its skipped
  groups take, then add a mutation that removes that path. If they take none,
  narrow the drill to what it does exercise.
- No mutation covers `Recovery` (`rs/moq-net/src/lite/subscriber/fills.rs`)
  for stale or already-accounted groups. #9982's instrumentation showed that
  `Recovery` opens only for later bursts. Make a drill reach it, and add a mutation
  that drill catches.

Decided 2026-11-30 (maintainer, /quest-plan): ✅ m3 (rejected: m0, Drop),
because this is test coverage that does not block the 0.22.0 cut.
