# 0.24.0: next cycle and low-priority work

## Goal

Low-priority work nobody waits on yet (benchmarks, speculative optimizations,
tooling, and lower-priority features), plus the `0.23.0` cycle cut
(`/quest/0.24.0/cut-0.23.0.md`), recurring cycle audits, and post-publication
install or archive proofs for artifacts `0.23.0` will publish.

## Plan

Holds the next cycle's queue and `0.23.0`'s cycle cut (which cannot live inside
`0.23.0` or `0.23.0-wire`, since it requires them). Once
[resplit-milestones](/quest/0.22.x/resplit-milestones/README.md) populates
`0.23.0` and `0.23.0-wire`, its closing PR replaces `## Parked` below with
`## Required` on `/quest/0.23.0/README.md` and `/quest/0.23.0-wire/README.md`.

After `0.23.0` publishes, create `0.23.x` / `0.23.x-later` / `0.24.0-wire` /
`0.25.0` as needed and retire finished `0.22.x` / `0.23.0` directories with
`quest rm` rather than shifting every remaining milestone directory.

## Parked

- until `0.23.0` and `0.23.0-wire` are populated - temporary gate while [resplit-milestones](/quest/0.22.x/resplit-milestones/README.md) migrates legacy `m1`-`m5`; its closing PR replaces this with `## Required` on `/quest/0.23.0/README.md` and `/quest/0.23.0-wire/README.md`
