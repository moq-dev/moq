# [M] Report or deliver every owed group to an ordered @moq/net reader across session loss

## Goal

An ordered `@moq/net` reader delivers every owed group whole, or reports it as a gap, before any higher group when a route dies, waiting for a replacement route within its delay budget.

Non-goals: public API or wire changes, lowering the new copy's resume point, a reader redesign, and the wider plain-reader differences in [#10497](https://github.com/moq-dev/moq/issues/10497).

## Plan

Imported 2026-12-22 from [#13264](https://github.com/moq-dev/moq/issues/13264).

Decided 2026-12-22 (maintainer, `/quest-import` of [#13264](https://github.com/moq-dev/moq/issues/13264)):
- ✅ Plan `[M]` quest in `0.22.0` waiting on Rust PR [moq-dev/moq#13184](https://github.com/moq-dev/moq/pull/13184) so `@moq/net` ports the settled logic without adding rework to draft `#13184` (rejected: starting in parallel; folding into `#13184`; closing in favor of the `0.23` rust2-wasm cutover).
- ✅ Between a route dying and its replacement arriving, wait within the reader's delay budget to recover the owed group, matching Rust [#13184](https://github.com/moq-dev/moq/pull/13184), rather than reporting the gap immediately (rejected: reporting the gap immediately).

### Verified root causes on `origin/main`

- `js/net/src/resume.ts:1364` (`#fillOwesBelow`) only checks copies marked `fills`, ignoring a dead route that has not been replaced yet, and `js/net/src/resume.ts:1838` is the only check before an ordered hand-out.
- `js/net/src/track.ts:8158` (`hooks.owes`) calls `#waitOwed` (`js/net/src/track.ts:9975`), which counts only missing groups while ignoring parked backfill groups and unresolved time starts (`#waitTimeStart` at `js/net/src/track.ts:9927`).
- `js/net/src/resume.ts:3409` (`owes` for nested fronts) has the same blind spot.
- Reproduction note: polling before or after a route switch makes no difference only for local copies. For real session-fed copies (`hooks.receiveTrack`), the strongest reproductions are the backfill cases: groups `2` and `4` are lost silently when the new route starts at `5`, and groups `8` and `9` are lost silently on time start `7` when the fill closes.

### Approach

1. Add failing tests to `js/net/src/resume.test.ts` using both session-fed copies (`hooks.receiveTrack`) and local copies.
2. Before an ordered hand-out (`js/net/src/resume.ts:1838`), wait if the serving route died owing a lower group, unless the track concluded or the reader's delay budget expired.
3. Make `hooks.owes` (`js/net/src/track.ts:8158`) count groups that are held but parked and unplaced time starts (`#waitTimeStart` at `js/net/src/track.ts:9927`), including through nested fronts (`js/net/src/resume.ts:3409` `owes`).
4. Keep a backfill copy (`#fillOwes` at `js/net/src/resume.ts:2843`) until its parked groups are read.
5. Port the final test cases from [moq-dev/moq#13184](https://github.com/moq-dev/moq/pull/13184) covering `died_owing_below`, `withheld`, `reached`, and `awaits_time` behavior, plus a nested-front test, a delay-budget expiry case, and verification against the existing JS resume model suite (`js/net/src/resume.model.test.ts`).

### Risks and invariants

- Every added wait must end on answer, drop, budget expiry, route end, or switch and arm a wakeup so no new hangs are introduced.
- With `delay.max: null`, wait as long as no replacement route appears.
- When the last route dies, still hand out held groups before surfacing the error.

Public API: none. Wire: none.

## Waiting

- moq-dev/moq: [moq-dev/moq#13184](https://github.com/moq-dev/moq/pull/13184) merges to `main`, settling the Rust ordered session-loss gap logic and tests to port to `@moq/net` (check with `gh pr view 13184 -R moq-dev/moq --json state`)

## Closes

- [#13264](https://github.com/moq-dev/moq/issues/13264)

## Related

- [Replay moq-net cache-oracle cases against the @moq/net reader](/quest/0.22.0/js-net-oracle-case-replay.md) - complementary JS reader lawfulness verification
- [Ship shared-.wasm crate family and retire the JS protocol port](/quest/0.23/rust2-wasm/retire-js-protocol-port.md) - future `0.23` retirement of hand-written `js/net`; this fix protects `0.22.x` JS readers until then
- [moq-dev/moq#13184](https://github.com/moq-dev/moq/pull/13184) - Rust counterpart fixing ordered session-loss gaps in `moq-net`
- [moq-dev/moq#12828](https://github.com/moq-dev/moq/pull/12828) - cache-oracle and recovery branch reachability suite
