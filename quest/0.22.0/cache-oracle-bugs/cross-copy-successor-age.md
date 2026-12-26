# [M] Preserve successor arrival age across relay copies

## Goal

A relay keeps the proven first-arrival time of a whole visible successor when a track copy is dropped and recreated. A descending live join never receives an open group past its proven maximum age, history reads still receive the complete group they fetched, and reported presentation timestamps remain separate from arrival clocks. The `live_join_on_a_cold_copy` case passes and leaves `KNOWN` in `rs/moq-net/tests/integration/cache_oracle/mod.rs`.

Boundaries and non-goals are no public API or wire changes. Keep the existing identity and content rules, preserve unfinished-group recovery, and avoid adding polling or an unbounded cross-copy history. Keep the oracle's existing open-successor reset exception unless a separate test and decision justify changing it.

## Plan

Decided 2026-12-26 by the maintainer for [#14261](https://github.com/moq-dev/moq/issues/14261). Implement the successor-arrival fix in this child quest and its epic index. Rejected alternatives are deferring the behavior to `0.22.x`, or narrowing the cache oracle until it stops checking the cross-copy age. Both leave a relay able to treat an old successor as newly arrived.

### Verified code locations on `origin/main`

- `rs/moq-net/tests/integration/cache_oracle/mod.rs:98-101` keeps `live_join_on_a_cold_copy` in `KNOWN` with an `Expired` rule. `rs/moq-net/tests/integration/cache_oracle/check.rs:791-821` measures the successor from its first arrival at that hop and uses that clock in the `unspent` check. The `reset` branch at `:799-813` intentionally accepts a later arrival as new when the successor was still open when its feed was released.
- `rs/moq-net/src/model/track/state/groups.rs:271-353` records a visible group in `production.arrivals` and writes `Slot::arrived`. Replacing the same visible key creates a new slot and currently sets its arrival to the replacement instant. `rs/moq-net/src/model/track/slot.rs:32-34` defines that field as the wall-clock start for this copy, so it must not be backdated by cross-copy state.
- `rs/moq-net/src/model/track/state/expiry.rs:14-27` (`unfed_expired`) and `:1366-1404` (`floor_moved`) use `Slot::arrived` for this copy's own freshness and floor retention. `:118-123` (`depart`) records the successor arrival that `:472-483` (`arrived_above`), `:521-550` (`superseded_at`), and `:949-983` (`poll_drift`) use to judge a predecessor, so all four paths may read a separate carried instant. `stamps` in the same module records presentation timestamps and must stay independent.
- `rs/moq-net/src/lite/subscriber/serve.rs:576-585` releases an idle copy, and `rs/moq-net/src/model/broadcast.rs:283-291` (`BroadcastState::cache_track`) replaces its `TrackWeak`. A replacement starts with `CacheState::default()` at `rs/moq-net/src/model/track/state/groups.rs:189`, so the per-copy `eviction.departed` and `production.arrivals` state cannot be the sole carrier. `rs/moq-net/src/model/track/state/lifecycle.rs:687-735` (`set_idle`) displaces unfinished visible groups and forgets their arrival runs. The fix needs a bounded handoff at the broadcast level or a transfer from the incumbent `TrackWeak` during `cache_track`, while finished history remains readable.
- `rs/moq-relay` has no second cache implementation for this path. Its relay sessions construct and retire `moq-net` track producers, so the copy drop and recreation behavior is in `rs/moq-net`'s track lifecycle rather than a relay-only table.

### Required behavior

1. Reproduce the saved schedule from `vectors/cache-oracle/cases/live_join_on_a_cold_copy.json` with the history range, cancellation, miss, fetch, and one-second descending live join. The replacement copy must carry the earliest valid arrival instant for the whole successor identity, so the live reader receives no open group beyond its proven age while the fetch still reads the whole group.
2. Preserve the identity invariant. Reusing a group key may retain its already-published content, immutable metadata, and declared final end. A conflicting replacement remains a protocol violation owned by that broadcast and must never panic, loop without a bound, or affect another broadcast.
3. Keep reported timestamps and arrival clocks separate. A reported largest or presentation stamp alone starts no wall clock. Keep `Slot::arrived` at this copy's arrival for `unfed_expired` and `floor_moved`. Store any carried instant separately and use it only when `depart`, `arrived_above`, `superseded_at`, and `poll_drift` judge a predecessor against its successor.
4. Keep history reads intact. A fetched copy may answer the group by key, but it must not reset the visible successor clock or make an open group appear whole. A partial group must never be served as a whole.
5. Keep cross-copy state strictly bounded and make it survive the reset. The carrier must live at the broadcast level or transfer from the incumbent `TrackWeak` during `BroadcastState::cache_track`; per-copy `eviction.departed` and `production.arrivals` cannot be the sole carrier. Any handoff record must be charged to the cache or pool, have a hard entry or LRU/expiry cap, and be retired when the corresponding cache gap, track, or expiry no longer needs it. The Rust arrival ledger is already capped at `ledger::MAX_RUNS` (`4096`) and billed per run by `ledger::RUN_OVERHEAD`; the departure index keeps only one useful departure per cache gap. A new map of every identity without such a bound is out of scope.

### Rust and JavaScript parity check

`js/net/src/track.ts` has the analogous internal lifecycle. `Producer.#publish` assigns `CachedGroup.arrived = now()`, `#departed` retains a departed arrival, and `#unfedExpired` and `#arrive` use those clocks. `js/net/src/ledger.ts:31-76` caps the corresponding arrival ledger at `MAX_RUNS = 4096`. `js/net/src/cache-oracle.replay.test.ts:564-582` already replays this vector, but its `canLose` logic excuses missing groups and does not assert the `Expired` outcome. Add a focused JS assertion that the stale open group is not delivered before concluding JS is unaffected. If the same externally visible reset occurs, mirror the internal correction and test in `js/net` in the same change. If it does not, leave JS unchanged and record why the Rust relay lifecycle is the only affected path. No public API or wire update is expected either way.

### Cases and verification

- Remove only `live_join_on_a_cold_copy` from `KNOWN` after the behavior is fixed, and verify the saved case passes twice in fresh processes.
- Add focused Rust coverage for a whole visible successor that is evicted or replaced, recreated on a new copy, and then judged by a new live reader. Cover both the retained successor-only arrival clock and the unchanged `Slot::arrived`, reported timestamp, or presentation stamp. Add explicit coverage for the existing open-successor reset exception. Strengthen the existing JavaScript replay with the expiry assertion described above.
- Run the resumed reader checks in `rs/moq-net/verify/README.md`, `quest check --base origin/main`, `just check`, and `just test interop --all` if the parity check changes Rust and JS together.

Public API: none. Wire: none.

## Closes

- [#14261](https://github.com/moq-dev/moq/issues/14261)
