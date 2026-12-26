# parked: outside-gated and speculative work

## Goal

Work waiting on something besides priority: an outside-world prerequisite
(hardware nobody on the team has, a partner or customer request, a hosting
provider's offer, or an upstream release), or a speculative feature or study
with no named consumer yet.

## Plan

Named `parked` (rather than `deferred`) so `comparePaths` sorts it after
`0.24`. A quest gated on the outside world keeps a condition quest or
`## Waiting` item beside it; a speculative quest stays here until a consumer
appears and is deleted if it goes stale.

Every cycle cut PR creates the successor cycle cut (for example
`/quest/0.25/cycle-cut.md`) and repoints this milestone's `## Required` to it in
the same PR before retiring the finished cut, so `parked` never unblocks when a cycle cut completes.

## Required

- [Cycle cut](/quest/0.24/cycle-cut.md) - the current cycle finishes before outside-gated or speculative work starts
