# [XS] Make fill.test.ts lite-05 missing-group FETCH test deterministic with a Manual clock

## Goal

Install a `Manual` clock in `js/net/src/fill.test.ts` (as `cache.test.ts` does) so `"fill: moq-lite-05 FETCH reads a group the publisher never cached, and NotFound for one it lacks"` no longer flakes with `StreamCode.Old` (52) instead of `StreamCode.NotFound` (51) under full-suite load.

## Plan

- Under full `bun test src` runs (especially on slower Windows hosts), wall-clock elapsed time causes the missing group to age out as `Old` instead of `NotFound`.
- Use a `Manual` clock in `fill.test.ts` so group-age verdicts do not depend on host scheduling speed.

## Closes

- [#10646](https://github.com/moq-dev/moq/issues/10646)
