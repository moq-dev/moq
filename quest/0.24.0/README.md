# 0.24.0: next cycle and low-priority work

## Goal

Low-priority work nobody waits on yet (benchmarks, speculative optimizations,
tooling, and lower-priority features), plus the current cycle's ending cut
(`/quest/0.24.0/cycle-cut.md`), recurring cycle audits, post-publication
install or archive proofs for artifacts the breaking cut will publish (such as
`c-publish.md`), and breaking retirements that wait on those proofs (such as
`c-retire.md`).

## Plan

Holds the next cycle's queue and the current cycle's ending cut (which cannot
live inside `0.23.0` or `0.23.0-wire`, since it requires them). The canonical
optional mid-cycle API cut and ending cycle-cut rollover rules (including
re-sorting leftover quests here by kind before parking `<v+1>.0`, releasing
`c-publish.md` into `<v>.x/release/`, keeping `c-retire.md` gated on
`cycle-cut.md` until moved into `<v+1>.0/`, and renaming `0.23.0-wire` after an
optional API cut) live in
[release-and-audits](/quest/0.22.x/resplit-milestones/release-and-audits.md)
and carry into `/quest/0.24.0/cycle-cut.md`.

Once [resplit-milestones](/quest/0.22.x/resplit-milestones/README.md) populates
`0.23.0` and `0.23.0-wire`, its closing PR replaces `## Parked` below with
`## Required` on `/quest/0.23.0/README.md` and `/quest/0.23.0-wire/README.md`.

## Parked

- until `0.23.0` and `0.23.0-wire` are populated - temporary gate while [resplit-milestones](/quest/0.22.x/resplit-milestones/README.md) migrates legacy `m1`-`m5`; its closing PR replaces this with `## Required` on `/quest/0.23.0/README.md` and `/quest/0.23.0-wire/README.md`
