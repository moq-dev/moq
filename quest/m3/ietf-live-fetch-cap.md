# [S] Cap live-group moq-transport FETCH at Largest Object

## Goal

A Rust `moq-transport` publisher caps any single-group `FETCH` of an open live group (draft 18 standalone, draft 20/22/23 filtered) at `Largest Object` instead of refusing it with `NOT_SUPPORTED`, while `moq-net`'s `moq-transport` subscriber avoids turning a live-capped response into a falsely finished group.

## Plan

Decided 2026-12-04 (maintainer, `/quest-plan` for IETF `FETCH` parity): ✅ cap all live-group `FETCH`es at `Largest Object` in Rust and JS per spec (draft-18 section 9.14, draft-20/22/23 section 3.2), superseding the 2026-11-05 refusal recorded in [unbounded-groups](/quest/m3/unbounded-groups/README.md) (rejected: capping only implicit-`Largest` filters and keeping the explicit past-edge refusal; placing in `m0` or `m2`).

### Root causes

1. In `rs/moq-net/src/ietf/publisher.rs`, `PrepareFetch::judge` leaves `range.end = Location { group: largest.group, object: 0 }` (whole group) for draft-20/22/23 filtered `FETCH`es with no explicit end (`Filter::Relative(1)`, `Filter::Absolute { end: None }`, `Filter::Unfiltered`), which `poll_settle` then rejects on an open live group with `NOT_SUPPORTED ("FETCH of a live group must end below its live edge")`. Existing tests missed this because `publish_pairs` finishes every group before fetching.
2. In `poll_settle` (`rs/moq-net/src/ietf/publisher.rs`), any non-joining `FETCH` on the open live group (`track.is_live()` and `key >= latest`) whose requested end reaches past the group's current edge is refused with `NOT_SUPPORTED` rather than capped at `Largest Object`.

### Implementation

- **Publisher (`rs/moq-net/src/ietf/publisher.rs`):**
  - Keep the whole-group bound (`object: 0`) through `PrepareFetch::judge` for `largest_filter` and whole-group requests, and apply the `Largest Object` cap inside `poll_settle` **only** once `group.poll_closed` is `Pending` and the requested group is still the open live group (`track.is_live()` and `track.latest_key().is_none_or(|latest| key >= latest)`). This guarantees that an older group still holding `Largest Object` (after a newer group was created with no objects yet) waits to finish instead of being truncated mid-group.
  - When `poll_settle` caps an open live group (whether from a `largest_filter` or an explicit end reaching past the live edge, including whole-group `object == 0` or `until > edge`), answer immediately up to the live group's current edge (`0..=largest.object`, respecting `proven_end` behind a hole) with `end_of_track: false` and no draft-23 `EndOfGroup` marker:
    - Draft-18: `FETCH_OK.end_location = { key, edge }` (exclusive, i.e. `largest.object + 1`).
    - Draft-20/22: `FETCH_OK.end_location = { key, largest.object }` (inclusive).
    - Draft-23: `REQUEST_OK` includes `LARGEST_OBJECT = { key, largest.object }`, and the fetch stream omits `EndOfGroup`/`EndOfTrack`.
  - Send `end_of_track: true` (draft-18..22) or `EndOfTrack` (draft-23) only when the response reaches the final object of a finished track (`!joined && complete && track.final_key() == key + 1`); send draft-23 `EndOfGroup` for other complete groups.
  - Keep existing behavior for:
    - `Start > Largest Object` (`INVALID_RANGE` when the group is held, `DOES_NOT_EXIST` when past every held group).
    - An older, non-live group still arriving (`key < latest`): wait for it to finish as `a_standalone_fetch_waits_for_an_older_group_to_finish` tests.
    - A fetch-only / idle copy with no known `Largest Object`: relative filters stay refused (`NOT_SUPPORTED`).
    - Draft-23 estimated `Largest Object` behind a hole: keep refusing a start or cap past the proven ID (`proven_end`).
- **Subscriber (`rs/moq-net/src/ietf/subscriber.rs`):**
  - Never mark a whole-group `FETCH` reply for group `G` as a complete finished group in the cache unless completion is proved, preventing a live-capped prefix from entering the cache as complete history:
    - **Draft-23:** `EndOfGroup` (`0x80`) or `EndOfTrack` (`0x81`) on the fetch stream proves `G` is complete. If `REQUEST_OK` carried `LARGEST_OBJECT` inside `G` and the stream ends without `EndOfGroup`/`EndOfTrack`, abort/refuse `G` instead of calling `producer.finish()`.
    - **Draft-20 and draft-22:** `FETCH_OK.end_location` is always inclusive `{G, K}` with no `EndOfGroup` marker, so a capped live-group reply is wire-identical to a complete non-final group. Completion of `G` is proved only if `FETCH_OK.end_of_track` is true (at the final group) or a strictly later group `> G` is independently known on the track (from `SUBSCRIBE_OK.largest.group > G`, `TRACK_STATUS_OK.largest.group > G`, a higher group in the same multi-group `FETCH`, or an already-received group `> G`). When neither holds, abort/refuse `G` rather than calling `producer.finish()` (live readers obtain `G` via `SUBSCRIBE` + `FILL_PARAMETERS`).
    - **Draft-18:** If `FETCH_OK.end_of_track` is false, no strictly later group `> G` is known on the track, and `FETCH_OK.end_location.object != 0`, abort/refuse `G` rather than calling `producer.finish()`. (When a strictly later group `> G` is known, a third-party publisher reporting `{G, last+1}` for a finished historical group still succeeds.)
    - For a live group whose front was shed (flights over `moq-transport`), refuse live-group flight replay on the subscriber/fill side (never caching a truncated prefix as complete), and update `rs/moq-net/tests/integration/flights.rs` and `rs/moq-net/src/session/tests.rs` to match.
- **Docs & tests:**
  - Update `doc/concept/standard.md` ("History is served one group at a time") to state that a `FETCH` of an open live group is capped at `Largest Object` while an older arriving group waits to finish, and that a draft-20/22 whole-group `FETCH` requires proof of completion (`end_of_track` or a later group) before caching as complete.
  - Add unit tests in `rs/moq-net/src/ietf/publisher.rs` covering draft-18, 20, 22, and 23 `FETCH` of an open live group for `Relative(1)`, `Absolute { end: None }`, `Unfiltered` (group 0), whole-group `{G, 0}..{G, 0}`, and past-edge `{G, 0}..{G, 100}` (verifying exact `FETCH_OK`/`REQUEST_OK` bounds, absence of `EndOfGroup` on draft-23, and streamed objects `0..=Largest`), plus a regression test where group `G+1` exists with no objects yet while `G` is still open so `Relative(1)` waits for `G` to finish instead of truncating it.
  - Add subscriber unit tests covering draft-18, 20, 22, and 23 verifying that an unproven/capped whole-group `FETCH` (including `fetch_group(0)` on an open live group over draft-22) is aborted/refused rather than cached as finished, while a group proved complete by `end_of_track`, a strictly later group, or draft-23 `EndOfGroup` succeeds.
  - Run `just test interop --all`.

Public API: none. Wire: none (conforms to existing moq-transport drafts 18, 20, 22, and 23).

## Related

- [Restore single-group moq-transport FETCH serving in js/net](/quest/m3/ietf-js-fetch.md) - mirrors these exact single-group rules in JavaScript
- [A relay answers a range FETCH by its upstream source](/quest/m3/ietf-range-fetch.md) - extends Rust relay FETCH to multi-group ranges with the same `Largest Object` cap
- [Unbounded groups](/quest/m3/unbounded-groups/README.md) - recorded the 2026-11-05 live-group refusal that this supersedes
