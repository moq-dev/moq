# parked: outside-gated and speculative work

## Goal

Work waiting on something besides priority: an outside-world prerequisite
(hardware nobody on the team has, a partner or customer request, a hosting
provider's offer, or an upstream release), or a speculative feature or study
with no named consumer yet.

## Plan

Named `parked` (rather than `deferred`) so `comparePaths` sorts it after
`0.24` and after legacy `m5` during migration. A quest gated on the outside
world keeps a condition quest or `## Waiting` item beside it; a speculative
quest stays here until a consumer appears and is deleted if it goes stale.

Once [resplit-milestones](/quest/0.22.0/resplit-milestones/README.md) creates
`/quest/0.24/cycle-cut.md`, its closing PR replaces `## Waiting` below with
`## Required` on `/quest/0.24/cycle-cut.md`. Every cycle cut PR creates the
successor cycle cut (for example `/quest/0.25/cycle-cut.md`) and repoints
this milestone's `## Required` to it in the same PR before retiring the
finished cut, so `parked` never unblocks when a cycle cut completes.

## Waiting

- Maintainer (action): until `/quest/0.24/cycle-cut.md` is created - temporary gate while [resplit-milestones](/quest/0.22.0/resplit-milestones/README.md) migrates legacy `m5` and creates the cycle cut; its closing PR replaces this with `## Required` on `/quest/0.24/cycle-cut.md`
