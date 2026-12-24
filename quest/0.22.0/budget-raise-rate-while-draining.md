# [S] Raise Budget rate while draining as link rate becomes known

## Goal

Some video keeps flowing through an uplink drop, and the longest freeze is no worse than before [#13496](https://github.com/moq-dev/moq/pull/13496).

Boundaries and non-goals: keep `phase = "additive"` (`just api-diff --deny` passes) and zero public API or wire changes; fix `Budget` draining in `js/net/src/connection/budget.ts` without raising the arbitrary `LEAST` (`64_000` bps) floor or reserving a video minimum in the allocator.

## Plan

### Root cause

- Introduced by [#13496](https://github.com/moq-dev/moq/pull/13496): in `js/net/src/connection/budget.ts`, when an uplink drops and a standing queue enters `draining` (`budget.ts:92-96`), `rate` can be cut down to `LEAST` (`64_000` bps, `budget.ts:36`) before the link's actual delivery rate `taken` (`budget.ts:156`) is observed.
- While still draining (`budget.ts:99-101`), `link` updates as `taken` becomes known (`link: Math.max(draining.link, taken ?? 0)`), but `rate` does not update, and repeat cuts cap `most` at `Math.min(estimate, phase.rate)` (`budget.ts:90`). That pins the budget at the old low cut and causes a ~2 s video freeze in `@moq/publish` until the queue finishes draining.
- `js/net/src/connection/budget.test.ts:289-297` misses this because it only checks averages 5 s after the drop (`mean(ticks, 25, 40)` for a drop at `secs = 20`).

### Settled approach

- ✅ While draining in `js/net/src/connection/budget.ts`, raise `rate` to half the link rate (`link * FLOOR`) as `link` becomes known, and ensure repeat cuts do not cap `rate` below `link * FLOOR` when `link` has risen above the initial cut (rejected: raising the arbitrary `64_000` bps `LEAST` floor; reserving a video minimum in the allocator).

### Verification

- Add a deterministic unit test in `js/net/src/connection/budget.test.ts` covering the first 2 s after an uplink drop, confirming `Budget` raises `rate` to `link * FLOOR` as `link` becomes known instead of staying pinned at `LEAST`.
- Confirm with a `cellular-step` benchmark run that some video keeps flowing through the drop and the longest freeze is no worse than before [#13496](https://github.com/moq-dev/moq/pull/13496).
- Run `just check`.

Public API: none (behavior-only bug fix). Wire: none.

## Closes

- [#13628](https://github.com/moq-dev/moq/issues/13628)
