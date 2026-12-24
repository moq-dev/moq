# [M] Fix relay NOT_FOUND race when a cached copy expires during an overlapping refetch

## Goal

Reproduce and fix the race (~2 of 1,120 refetches in
[moq-dev/moq#13370](https://github.com/moq-dev/moq/issues/13370)) where a relay
answers `NOT_FOUND` for a group its publisher still serves when the relay's own
cached copy passes `max_age` during an overlapping bounded subscribe and
one-shot fill / refetch, without re-introducing hit-extends-lifetime.

Non-goals: adding retries in `moq-hls`; changing `max_age` trust semantics
([moq-dev/moq#11077](https://github.com/moq-dev/moq/pull/11077)); hand-written
`js/net` (retiring in `0.23` per
[retire-js-protocol-port](/quest/0.23/rust2-wasm/retire-js-protocol-port.md)).

## Plan

Imported 2026-12-23 from
[moq-dev/moq#13370](https://github.com/moq-dev/moq/issues/13370).

Decided 2026-12-23 (maintainer, `/quest-import` of
[#13370](https://github.com/moq-dev/moq/issues/13370)):
- Plan a repro-first quest in `rs/moq-net` to reproduce and fix the `NOT_FOUND`
  race at the `unfed_expired` boundary without re-introducing
  hit-extends-lifetime (rejected: retrying 404s in `moq-hls`, relaxing
  `max_age` trust).

### Verified code paths on `main`

- `rs/moq-net/src/model/track/state.rs:537-550`: `TrackState::unfed_expired`
  expires a held, finished, whole group with no live feed (`!fed.feeds_from`)
  and no successor (`arrival` and `departed_above` both `None`) once
  `slot.arrived < opened`, `self.aged(slot.arrived, bound)`, and
  `!self.fill_held(key)`.
- `rs/moq-net/src/model/track/state.rs:566-576`: `TrackState::expire_unfed`
  evicts that slot via `lose` + `let_go`, called from bounded range reads
  (`rs/moq-net/src/model/track/subscriber.rs:556-571`), `parked_whole`
  (`rs/moq-net/src/model/track/consumer.rs:739-741`), and
  `Fetching::cached_or_queued`
  (`rs/moq-net/src/model/track/consumer.rs:1657-1658`).
- `rs/moq-net/src/model/track/state.rs:3511-3602`: `TrackState::insert_group`
  stamps `arrived: now` (`state.rs:3593`) when inserting a `Slot`, and updates
  `fill_holds` (`state.rs:3625-3629`).
- `rs/moq-net/src/lite/subscriber/fills.rs:943-1197`: `Recovery::poll` drives
  one-shot `SUBSCRIBE+FIN` recovery fills; on `Recv::Ended if *finished`
  (`fills.rs:1126-1166`), it ends with `StreamError::NotFound` once
  `tail.covers(groups) && !tail.is_reading()` or after `Settle` completes
  (`fills.rs:966-976`).
- `rs/moq-net/tests/integration/max_age_cache.rs`: existing simulated-clock
  (`kio::clock::sim`) oracle comparing a warm relay against a cold relay across
  `moq-lite-07+` for both `Read::Fetch` and `Read::Range`.

### Approach (repro-first)

1. **Reproduce on simulated clock**: extend
   `rs/moq-net/tests/integration/max_age_cache.rs` to overlap a bounded
   subscribe (`Read::Range`) with a one-shot fill / fetch (`Read::Fetch`) at
   the `unfed_expired` expiry instant while sweeping upstream delivery delay.
   Keep the publisher holding the group (as in `#13370`, where the exporter
   follows headers only so the relay's payload copy has no live feed or
   successor) and verify the warm relay fails with `NOT_FOUND` while the cold
   relay serves the group.
2. **Pinpoint and fix the dropping layer**: trace whether the freshly landed
   group is lost in `unfed_expired` / `expire_unfed` vs. `insert_group`
   (`arrived: now` and `fill_holds`), in `RangeFills::poll` / `Recovery::poll`
   (`Recv::Ended` / `tail.covers` / `Settle` ordering), or in bounded cursor
   re-lookup after expiry. Fix the root cause so a freshly fetched group serves
   the waiting reader and cannot be answered `NOT_FOUND` while upstream still
   serves it, without extending a cached copy's lifetime on hits (preserving
   [moq-dev/moq#11077](https://github.com/moq-dev/moq/pull/11077)).

### Verification

- `rs/moq-net/tests/integration/max_age_cache.rs`:
  - Simulated-clock upstream-delay sweep overlapping bounded subscribe and
    one-shot fill across the `unfed_expired` expiry instant fails before the
    fix and passes after.
  - "Warm relay answers as cold relay does" invariant at the expiry boundary:
    when the publisher still serves the group, the warm relay serves it (never
    `NOT_FOUND`); once the publisher drops it, the warm relay matches the cold
    relay; existing fresh-hit tests continue to pass without extending lifetime
    on cache hits.

Public API: none. Wire: none.

## Closes

- [#13370](https://github.com/moq-dev/moq/issues/13370)

## Related

- [moq-dev/moq#11077](https://github.com/moq-dev/moq/pull/11077) - removed hit-extends-lifetime so a relay's cache trusts the publisher's `max_age` (do not regress)
- [moq-dev/moq#13365](https://github.com/moq-dev/moq/pull/13365) - branch where the 2/1,120 refetch 404s were observed
- [moq-dev/moq#13166](https://github.com/moq-dev/moq/pull/13166) - reported earlier unexplained 404s on 14 to 18 s old segments
- [Ship shared-.wasm crate family and retire the JS protocol port](/quest/0.23/rust2-wasm/retire-js-protocol-port.md) - why hand-written `js/net` is skipped
