# [S] Measure and reduce JS group-expiry checks when several reads are stalled

## Goal

Fix the unmatched control in `js/net/bench/track.ts` and eliminate the O(subscribers x stalled_groups) recomputation per new group arrival in `@moq/net`'s `Expired.#watch()` (`js/net/src/group.ts` / `js/net/src/track.ts`), verified with before/after matched benchmark measurements.

Non-goals: changing public `@moq/net` APIs or expiry semantics.

## Plan

Tracked in [moq-dev/moq#10267](https://github.com/moq-dev/moq/issues/10267).

Today `Subscriber.#guard()` attaches `hooks.expireGroup` subscribing every held group independently to 7 signals (`groups`, `timelineChanged`, `wall.revision`, `update.revision`, `info`, `#cursor`, `closed`), recomputing `#drift()` and `#staleAt()` for every stalled group on every arrival (1.9 to 3.4 ms/group at 16x16). Also `js/net/bench/track.ts` uses different `window`/`clock` step sizes for `held > 0` vs `held === 0`.

Steps:
- Fix `js/net/bench/track.ts` to use a matched control swept across both subscribers and stalled groups (`AGENTS.md`), and record the baseline.
- Replace per-group 7-signal subscriptions with a shared per-subscriber expiry check / deadline-ordered queue (caching `#drift()` per revision) and measure before/after.
- Verify all `js/net` expiry tests pass unchanged.

Public API: none. Wire: none.

## Related

- [Hot-path waste](/quest/0.24/perf/hot-path-waste.md) - sibling perf quest in `js/net`

## Closes

- [#10267](https://github.com/moq-dev/moq/issues/10267)
