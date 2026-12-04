# [S] Cap live-group moq-transport FETCH at Largest Object

## Goal

A Rust `moq-transport` publisher caps open live-group single-group `FETCH`es that use implicit-`Largest` filters (`Filter::Relative(1)`, `Filter::Absolute { end: None }`, `Filter::Unfiltered` on drafts 20, 22, and 23) at `Largest Object` on origin tracks and `moq-lite`-relayed tracks, while keeping explicit whole-group and past-edge live-group `FETCH`es refused (`NOT_SUPPORTED`) on every draft (18, 20, 22, and 23) so rolling upgrades and finished latest groups stay unambiguous, and both Rust and JavaScript `moq-transport` subscribers guard whole-group draft-23 `RangeFetch` replies against finishing without `EndOfGroup`/`EndOfTrack`.

## Plan

Decided 2026-12-04 (maintainer, `/quest-plan` for IETF `FETCH` parity, amended during review of [moq-dev/moq#10630](https://github.com/moq-dev/moq/pull/10630)): ✅ cap open live-group `FETCH`es at `Largest Object` only for implicit-`Largest` filters (`largest_filter`: `Relative(1)`, `Absolute { end: None }`, `Unfiltered` on drafts 20, 22, and 23) on origin tracks and `moq-lite`-relayed tracks (never below `live_edge_for`), keep explicit whole-group (`{G, 0}..{G, 0}` on draft 18, `Absolute { end: Some({G, None}) }` on drafts 20/22/23) and past-edge live-group `FETCH`es refused (`NOT_SUPPORTED`) on every draft (18, 20, 22, and 23), keep open live `largest_filter` `FETCH`es on `moq-transport`-relayed tracks refused from cache here until [ietf-range-fetch](/quest/m3/ietf-range-fetch.md) proxies `FETCH` upstream, and land the draft-23 `EndOfGroup`/`EndOfTrack` subscriber guard in both Rust and JS here for third-party draft-23 publishers, partially superseding the 2026-11-05 refusal in [unbounded-groups](/quest/m3/unbounded-groups/README.md) for implicit-`Largest` filters (rejected: capping explicit whole-group or past-edge live `FETCH`es on draft 18, which breaks rolling upgrades against released Rust/JS relays and breaks fetch-only reads of third-party finished latest groups with exact `End Location`; capping explicit whole-group live `FETCH`es on drafts 20/22 or opt-in draft 23; capping `moq-transport`-relayed tracks at local cache edge without upstream proxying; leaving `moq-lite`-relayed tracks refused until `ietf-range-fetch`; placing in `m0` or `m2`).

### Root causes

1. In `rs/moq-net/src/ietf/publisher.rs`, `PrepareFetch::judge` leaves `range.end = Location { group: largest.group, object: 0 }` (whole group) for draft-20/22/23 `largest_filter` `FETCH`es (`Filter::Relative(1)`, `Filter::Absolute { end: None }`, `Filter::Unfiltered`), which `poll_settle` then rejects on an open live group with `NOT_SUPPORTED ("FETCH of a live group must end below its live edge")`. Existing tests missed this because `publish_pairs` finishes every group before fetching.
2. Neither Rust nor JavaScript `moq-transport` draft-23 subscribers check for `EndOfGroup` (`0x80`) or `EndOfTrack` (`0x81`) when a third-party draft-23 publisher answers a whole-group `RangeFetch` with `REQUEST_OK.LARGEST_OBJECT` inside the requested group, so a third-party live-capped prefix would be cached as finished on clean FIN.

### Implementation

- **Publisher (`rs/moq-net/src/ietf/publisher.rs`):**
  - Keep the whole-group bound (`object: 0`) through `PrepareFetch::judge` for `largest_filter` and whole-group requests, and apply the `Largest Object` cap inside `poll_settle` **only** when all of these hold:
    - `group.poll_closed` is `Pending`.
    - `!joined`: draft-18 joining `FETCH`es stay exempt from the live-group cap and keep waiting (`Poll::Pending`) for their saved boundary, rejecting if the group finishes short of it.
    - The request is not already satisfied by a bounded range inside the local edge (`range.until(key).is_some_and(|until| until <= local_edge)` returns the bounded outcome and preserves the requested end).
    - `largest_filter.is_some()` (implicit-`Largest` filter on drafts 20, 22, and 23: `Relative(1)`, `Absolute { end: None }`, `Unfiltered`). Explicit whole-group and explicit past-edge live-group `FETCH`es keep returning `NOT_SUPPORTED ("FETCH of a live group must end below its live edge")` on every draft (18, 20, 22, and 23).
    - The track's live edge is locally authoritative for `moq-transport`: either an origin track (local publisher) or a `moq-lite`-relayed track (`track.ietf().is_none()`), where this relay is the `moq-transport` edge and `moq-lite` has no live-object-edge `FETCH`. On a `moq-transport`-relayed track (`track.ietf().is_some()`), keep returning `NOT_SUPPORTED` for open live `largest_filter` `FETCH`es from cache here rather than guessing an unprovable upstream live edge; [ietf-range-fetch](/quest/m3/ietf-range-fetch.md) proxies those upstream.
    - Check the live edge via `live_edge_for(track, timed)`:
      - Only treat `key` as the open live group when `track.is_live()` and `live_edge.latest.is_none_or(|latest| key >= latest)` (so an older arriving group `key < latest` waits to finish instead of being truncated mid-group).
      - Never cap below `live_edge.largest`: if `live_edge.largest` is in `key` and `local_edge <= live_edge.largest.object`, wait (`Poll::Pending`) until `local_edge` reaches it.
      - Require a non-empty capped range inside `key` with no hole (`proven_end(group, timed).is_none()`): `local_edge > 0` and `local_edge > skip` (where `local_edge = group_last_id(group, timed).map_or(0, |last| last.saturating_add(1))`). If the open live group has no objects yet (`local_edge == 0`), keep waiting (`Poll::Pending`) rather than sending an empty capped reply that looks finished on the wire; if `skip >= local_edge`, refuse rather than sending an empty capped reply.
  - Return an explicit settlement enum from `poll_settle` (for example `Settle::Finished(u64)`, `Settle::Bounded`, `Settle::Capped(u64)`) instead of overloading `Ok(None)`, so `answer()` never hits `until.expect("a live group's range is bounded")` or falls back to `range.end`:
    - `Settle::Finished(end)`: `complete = until.is_none_or(|u| u >= end)`, `stop = until.map_or(end, |u| u.min(end)).max(skip)`. Send `end_of_track: true` (draft-18..22) or `EndOfTrack` (draft-23) only when `!joined && complete && track.final_key() == key + 1`; send draft-23 `EndOfGroup` for other complete groups.
    - `Settle::Bounded`: bounded request with `until <= local_edge` (`complete = false`, `end_of_track = false`, no `EndOfGroup`, `stop = until.max(skip)`, slice `until: Some(until)`). Preserve the requested inclusive end `until - 1` on drafts 20 and 22 (never widen `end_location` to `largest.object`) and `range.end` on draft 18.
    - `Settle::Capped(capped_edge)`: `largest_filter` capped at snapshot `capped_edge` (`capped_edge > skip`, `complete = false`, `end_of_track = false`, no `EndOfGroup`/`EndOfTrack`, `stop = capped_edge`, slice `until: Some(capped_edge)`):
      - Drafts 20 and 22: `FETCH_OK.end_location = Location { group: key, object: capped_edge - 1 }` (inclusive).
      - Draft 23: set `REQUEST_OK.largest = Some(Location { group: key, object: capped_edge - 1 })` from the **same** `capped_edge` snapshot rather than calling `fetch_largest` again in `answer()`, so a new object arriving between `poll_settle` and `answer()` cannot advertise a `LARGEST_OBJECT` past the stream's `stop`.
  - Keep existing behavior for:
    - `Start > Largest Object` (`INVALID_RANGE` when the group is held, `DOES_NOT_EXIST` when past every held group).
    - An older, non-live group still arriving (`key < latest`): wait for it to finish as `a_standalone_fetch_waits_for_an_older_group_to_finish` tests.
    - A fetch-only / idle copy with no known `Largest Object`: relative filters stay refused (`NOT_SUPPORTED`).
    - Draft-23 estimated `Largest Object` behind a hole: keep refusing a start or cap past the proven ID (`proven_end`).
- **Draft-23 subscriber truncation guard (Rust `rs/moq-net/src/ietf/subscriber.rs` and JS `js/net/src/ietf/subscriber.ts`, `js/net/src/ietf/range.ts`):**
  - Land both Rust and JS together (Cross-Package Sync), scoped strictly to whole-group `RangeFetch` / `#runRangeFetch` answers (never `#runJoiningFetch` or bounded fills):
    - On draft-23, `EndOfGroup` (`0x80`) or `EndOfTrack` (`0x81`) on the fetch stream proves group `G` is complete. If `REQUEST_OK` carried `LARGEST_OBJECT` inside `G` and the stream ends cleanly without `EndOfGroup`/`EndOfTrack` for `G`, refuse `G` (so it can be retried) instead of calling `producer.finish()`, protecting against third-party draft-23 publishers that cap whole-group live `FETCH`es.
    - Drafts 18, 20, and 22 need no subscriber completion heuristic because our publishers keep explicit whole-group live `FETCH`es refused on every draft, preserving rolling upgrades with released Rust/JS relays, third-party draft-18 finished latest-group fetches, `a_group_fetch_stays_within_its_end_location`, `flights.rs::moq_transport_refuses_a_replay_of_a_live_group`, and `flights.rs::moq_transport_relays_a_cold_finished_group`.
- **Docs & tests:**
  - Update `doc/concept/standard.md` ("History is served one group at a time") and `doc/bin/relay/config.md` (`[cache]` replay paragraph) to state clearly that explicit whole-group and past-edge live-group `FETCH`es remain refused on every `moq-transport` draft (so live-group flight replay stops there), while implicit-`Largest` filters (`Relative(1)`, `Absolute { end: None }`, `Unfiltered` on drafts 20/22/23) cap at `Largest Object` on origin and `moq-lite`-relayed tracks and return a prefix rather than a whole-group replay, and older arriving groups wait to finish.
  - Add unit tests in `rs/moq-net/src/ietf/publisher.rs` covering:
    - Open live-group `Relative(1)`, `Absolute { end: None }`, and `Unfiltered` (group 0) capped on drafts 20, 22, and 23 (on origin and `moq-lite`-relayed tracks), verifying draft-23 omits `EndOfGroup` and derives `LARGEST_OBJECT` from the same snapshot even if a new object arrives before `answer()`.
    - Bounded draft-20/22 `FETCH` (e.g. `0..=2` while live holds `0..=9`) preserving `FETCH_OK.end_location = { G, 2 }` rather than widening to `9`.
    - Explicit whole-group and past-edge live-group `FETCH`es staying refused (`NOT_SUPPORTED`) on drafts 18, 20, 22, and 23.
    - Open live `largest_filter` `FETCH` on a `moq-transport`-relayed track staying refused (`NOT_SUPPORTED`) rather than capping at a stale local cache edge.
    - Open live group with no objects yet not emitting an empty capped reply.
    - Draft-18 joining `FETCH` staying exempt from the cap and waiting for its saved boundary.
    - Regression test where group `G+1` exists with no objects yet while `G` is still open so `Relative(1)` waits for `G` to finish instead of truncating it.
  - Add Rust (`rs/moq-net/src/ietf/subscriber.rs`) and JS (`js/net/src/ietf/subscriber.test.ts` / `range.test.ts`) unit tests for the draft-23 whole-group `RangeFetch` `EndOfGroup` guard (refusing without `EndOfGroup` when `REQUEST_OK` carried `LARGEST_OBJECT` in `G`; accepting with `EndOfGroup`/`EndOfTrack`), keeping `flights.rs::moq_transport_relays_a_cold_finished_group`, `flights.rs::moq_transport_refuses_a_replay_of_a_live_group`, and `a_group_fetch_stays_within_its_end_location` green.
  - Run `just test interop --all`.

Public API: none. Wire: none (conforms to existing moq-transport drafts 18, 20, 22, and 23).

## Related

- [Restore single-group moq-transport FETCH serving in js/net](/quest/m3/ietf-js-fetch.md) - mirrors these exact single-group rules in JavaScript
- [A relay answers a range FETCH by its upstream source](/quest/m3/ietf-range-fetch.md) - extends Rust relay FETCH to multi-group ranges and proxies `moq-transport`-upstream FETCHes upstream
- [Unbounded groups](/quest/m3/unbounded-groups/README.md) - recorded the 2026-11-05 live-group refusal that this partially supersedes for implicit-`Largest` filters
