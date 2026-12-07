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
live inside `0.23.0` or `0.23.0-wire`, since it requires them). Whichever
breaking cut publishes an artifact (an optional mid-cycle `0.23.0` API cut or
the ending wire cut) moves its post-publication proof (such as `c-publish.md`)
into the new active patch milestone (`<published>.x/release/`) and drops its
cut `Required` so verification runs immediately instead of staying parked in
the next API milestone, while keeping breaking retirements that depend on that
proof (such as `c-retire.md`) in the next gated breaking API milestone
(`<published+1>.0/`). The cycle cut derives its target minor from the last
published minor (`0.23.0` if no mid-cycle API cut shipped, or `0.24.0` if an
optional `0.23.0` API cut shipped first) and creates successor milestones
(`<published>.x`, `<published>.x-later`, `<next>.0-wire`, `<next+1>.0`) from
that published minor, moving the recurring on-demand cut into
`<published>.x/release/cut.md` and retiring finished version directories with
`quest rm` rather than shifting every remaining milestone.

Once [resplit-milestones](/quest/0.22.x/resplit-milestones/README.md) populates
`0.23.0` and `0.23.0-wire`, its closing PR replaces `## Parked` below with
`## Required` on `/quest/0.23.0/README.md` and `/quest/0.23.0-wire/README.md`.

## Parked

- until `0.23.0` and `0.23.0-wire` are populated - temporary gate while [resplit-milestones](/quest/0.22.x/resplit-milestones/README.md) migrates legacy `m1`-`m5`; its closing PR replaces this with `## Required` on `/quest/0.23.0/README.md` and `/quest/0.23.0-wire/README.md`
