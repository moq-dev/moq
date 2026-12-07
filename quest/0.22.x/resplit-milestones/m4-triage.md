# [L] Re-split legacy m4 into versioned milestones

## Goal

Every quest and epic in `quest/m4/` (183 quests: 10 epics and 131 top-level
quests) is classified against `moq.pro` and `kixel.ai` consumers and moved into
`0.22.x`, `0.22.x-later`, `0.23.0`, `0.23.0-wire`, `0.24.0`, or `parked`,
leaving `quest/m4/` drained (other than any quest blocked on a still-claimed
legacy `m3` prerequisite).

## Plan

Follow the shared rubric, downstream consumer map, and mechanical rules in
[resplit-milestones](/quest/0.22.x/resplit-milestones/README.md).

This quest runs after the four `m3` batches so cross-milestone `m4 -> m3`
`Required` links already point to `0.22.x`..`0.24.0`. `0.22.0` already merged
into `release` via [moq-dev/moq#10834](https://github.com/moq-dev/moq/pull/10834)
(`c17e69b04d`), so promoting `m4` quests once the `m3` batches finish does not
pull capacity away from the `0.22.0` cut.

Concrete promotions surfaced from `moq.pro` and `kixel.ai` quest trees (verify
each quest's breaking status and prerequisites before placing):
- Promote to `0.22.x` (needed by `moq.pro` `m2`): `relay-handoff-routes.md`,
  `archive-dvr.md` (if patch-safe).
- Promote to `0.22.x-later` (needed by `moq.pro` `m2`-`m3` or `kixel.ai` `m2`):
  `gpu-health.md`, `capture-cursor.md`, `capture-portal-session.md`,
  `hang-thumbnail.md`, `quic-deadline.md`, `quic-multipath-redundancy.md`, plus
  any `perf/` / `relay-fast-path/` / `qmux-consolidation/` items that belong in
  Wave 2 hardening/perf rather than `0.24.0`.
- Move remaining low-priority optimizations, benchmarks, and next-cycle features
  nobody waits on yet to `0.24.0` (or `parked` if speculative/outside-gated).
- Skip any quest whose `Required` prerequisite is still in `m3` (because of an
  open claim PR) and list skipped paths in the PR body for the closing sweep.
- Move with `quest mv` and verify with `quest check` and `just check`.

## Required

- [m3 epics](/quest/0.22.x/resplit-milestones/m3-epics.md) - moves `m3` epic prerequisites before `m4` dependents
- [m3 top-level a-g](/quest/0.22.x/resplit-milestones/m3-top-a-g.md) - moves `m3` `[a-g]` prerequisites before `m4` dependents
- [m3 top-level h-p](/quest/0.22.x/resplit-milestones/m3-top-h-p.md) - moves `m3` `[h-p]` prerequisites before `m4` dependents
- [m3 top-level q-z](/quest/0.22.x/resplit-milestones/m3-top-q-z.md) - moves `m3` `[q-z]` prerequisites before `m4` dependents
