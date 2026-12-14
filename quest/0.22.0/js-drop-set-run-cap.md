# [S] Bound a received JS track's final runs at 1024

## Goal

A received `@moq/net` track keeps at most 1024 final skip and drop runs, even when its peer fragments the verdicts and the pool has no idle expiry. Stale hints have a separate bound so they cannot displace final verdicts. A local publisher keeps the skips its cached groups and declared end depend on.

## Plan

Found in [moq-dev/moq#11538](https://github.com/moq-dev/moq/pull/11538). In `js/net/src/track.ts`, `#setDrops` updates the `DropSet` and its expiry index. Only idle expiry reclaims these runs and it can be disabled. JS has no byte budget or debt fold.

- On received copies (`#wire`), mirror Rust's `TrackState::trim_drops`. Keep the highest `MAX_FINAL_RUNS = 1024` final runs and at most `ledger.ts`'s `MAX_RUNS` stale runs. Bound expiry entries too, including when refreshing part of a coalesced verdict. Check splits as well as insertions.
- Reuse `#expireDrops` accounting. Read the skips first, clear both indexes and call `#forgot`. Preserve idle expiry and avoid scanning local pins on append.
- Test disjoint skips and drops with and without expiry, including a low-key replay below a full window. A stale flood must leave the final window intact. Check that a local track with more than 1024 cached groups keeps the skips between them.

No public API or wire change.
