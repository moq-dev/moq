# [M] Align direct and relayed bounded live joins past fresh pre-join evictions

## Goal

Align direct (`0` links) and relayed (`1+` links) bounded live joins in both Rust `moq-net` and JS `@moq/net` so fresh pre-join evicted groups are reported nowhere (starting direct joins at the first held group, matching relays), pinned with `publisher_accounting` integration parity tests on both sides.

## Plan

Decided 2026-12-18 (maintainer, `/quest-import` of [#12560](https://github.com/moq-dev/moq/issues/12560)):

- ✅ Report fresh pre-join evicted groups nowhere: start direct bounded live joins at the first held group to match relay behavior (rejected: reporting them everywhere via upstream `SUBSCRIBE_START`; accepting direct-vs-relayed divergence).

Context: [moq-dev/moq#12513](https://github.com/moq-dev/moq/pull/12513) aligned only *stale* pre-join evictions (`past_stale_departures` in `rs/moq-net/src/model/track/state.rs:2233`). Because a relay's upstream answers bounded live joins with `TrackState::join_start` (`#joinStart` in `js/net/src/track.ts:5485`), which walks only held groups, a group evicted before a bounded live join that is still fresh under `max` yields `group 1000, end` through 1–2 relay hops while a direct (`0`-link) reader places the join at time 0 and emits `gap 0..1 not found, group 1000, end`.

Steps:

- In Rust `rs/moq-net/src/model/track/state.rs` (and callers of `past_stale_departures` / bounded live join placement): start direct bounded live joins at the first held group past pre-join evictions regardless of whether the evicted group is stale or fresh, while preserving explicit `Position::Time`/`Oldest` miss reporting and post-join eviction reporting.
- Mirror the exact same direct bounded live join placement in JS `js/net/src/track.ts` per `AGENTS.md` Cross-Package Sync.
- Add the fresh pre-join eviction case (mirroring `"stale expired"` with `max`/`widened` raised to 1 hour so evicted group 0 stays fresh) to both `rs/moq-net/tests/integration/publisher_accounting.rs` and `js/net/src/publisher_accounting.test.ts`, verifying `group 1000, end` at 0, 1, and 2 links (cold and warm).

Public API: none (behavior parity). Wire: none.

## Closes

- [#12560](https://github.com/moq-dev/moq/issues/12560)
