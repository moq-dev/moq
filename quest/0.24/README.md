# 0.24: next cycle and low-priority work

## Goal

Low-priority work nobody waits on yet (benchmarks, speculative optimizations,
tooling, and lower-priority features), plus the current cycle's ending cut
(`/quest/0.24/cycle-cut.md`), the recurring `audit-api.md`, post-publication install
or archive proofs for artifacts the breaking cut will publish (such as
`c-publish.md`), and breaking retirements that wait on those proofs (such as
`c-retire.md`).

## Plan

Holds the next cycle's queue and the current cycle's ending cut (which cannot
live inside `0.23`, since it requires `0.23`). The canonical ending cycle-cut
rollover rules (sorting leftover quests here into `<v>.0`, `<v>.x`, `<v+1>`,
and `<v+2>`, releasing `c-publish.md` into `<v>.0/release/`, and keeping
`c-retire.md` gated on `cycle-cut.md` until moved into `<v+1>/`) live in
[the cycle cut](/quest/0.24/cycle-cut.md), which carries them into its
successor.

Also holds 12 patch-safe nice-to-haves moved out of `0.23` on 2026-12-27 (originally punted from `0.22.x` in `#14540`): their plans may still reference `0.22.x` or pre-`0.23` code paths, so re-verify them against `main` before starting.

Blocked on [0.23](/quest/0.23/README.md) so `quest-run` never starts next-cycle
work before the current breaking cycle finishes.

## Required

- [0.23](/quest/0.23/README.md) - breaking API and wire changes finish before next-cycle work starts
