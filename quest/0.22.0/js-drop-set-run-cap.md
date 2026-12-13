# [S] Cap a JS track's drop set at MAX_RUNS runs

## Goal

`@moq/net`'s per-track drop set (`DropSet` in `js/net/src/drops.ts`, written by `#setDrops` in `js/net/src/track.ts`) holds at most `MAX_RUNS` runs (`js/net/src/ledger.ts`), however a peer fragments its `SUBSCRIBE_SKIP`, `SUBSCRIBE_DROP`, and `SUBSCRIBE_OLD` runs, so a publisher flooding disjoint skips through a relay cannot grow every JS reader's memory without bound.

Non-goals: a byte budget or a final-run floor (nothing in `@moq/net` evicts for bytes, so no pressure sheds a run a reader has yet to report).

## Plan

Found by [moq-dev/moq#11538](https://github.com/moq-dev/moq/pull/11538), which caps the Rust drop set the same way (`TrackState::change_drops` in `rs/moq-net/src/model/track/state.rs`): past `ledger::MAX_RUNS` runs it forgets the lowest run a reclaim may take (below `#keptDrops()`, not `#pinsDrops`), stale (`old`) runs first, then the lowest final one, through the same accounting `#expireDrops` uses (`#forgot`, reading each run's skips first). Today only `#expireDrops` ever forgets a run, and a pool with no idle window (`Config.expiry` omitted, the default) never runs it.

- Enforce the cap in `#setDrops` after an insertion, mirroring the Rust order and comments.
- Test it in `js/net` the way `a_skip_flood_stays_bounded_without_a_capacity` (`rs/moq-net/src/model/track/test.rs`) does: a received copy in a pool with no expiry, flooded with twice `MAX_RUNS` disjoint skips and one stale run, keeps `MAX_RUNS` runs, the newest skips, and forgets the stale run first.

Public API: none. Wire: none.
