# [S] Cap live-group moq-transport FETCH at Largest Object

## Goal

A Rust `moq-transport` publisher caps any single-group `FETCH` of an open live group (draft 18 standalone, draft 20/22/23 filtered) at `Largest Object` instead of refusing it with `NOT_SUPPORTED`, while `moq-net`'s `moq-transport` subscriber avoids turning a live-capped response into a falsely finished group.

## Plan

Decided 2026-12-04 (maintainer, `/quest-plan` for IETF `FETCH` parity): ✅ cap all live-group `FETCH`es at `Largest Object` in Rust and JS per spec (draft-18 section 9.14, draft-20/22/23 section 3.2), superseding the 2026-11-05 refusal recorded in [unbounded-groups](/quest/m3/unbounded-groups/README.md) (rejected: capping only implicit-`Largest` filters and keeping the explicit past-edge refusal; placing in `m0` or `m2`).

### Root causes

1. In `rs/moq-net/src/ietf/publisher.rs`, `PrepareFetch::judge` sets `range.end = Location { group: largest.group, object: 0 }` (unbounded whole group) for draft-20/22/23 filtered `FETCH`es with no explicit end (`Filter::Relative(1)`, `Filter::Absolute { end: None }`, `Filter::Unfiltered`), instead of bounding them at `Largest Object` (`object: largest.object + 1`, with overflow handled as `0`). On an unclosed live group, `poll_settle` then rejects them with `NOT_SUPPORTED ("FETCH of a live group must end below its live edge")`. Existing tests missed this because `publish_pairs` finishes every group before fetching.
2. In `poll_settle` (`rs/moq-net/src/ietf/publisher.rs`), any non-joining `FETCH` on the live group (`track.is_live()` and `key >= latest`) whose requested end reaches past the group's current edge is refused with `NOT_SUPPORTED` rather than capped at `Largest Object`.

### Implementation

- **Publisher (`rs/moq-net/src/ietf/publisher.rs`):**
  - In `PrepareFetch::judge`, bound `largest_filter` ranges to `Largest Object` (`largest.object.checked_add(1).unwrap_or(0)` in `FetchRange`, and cap any explicit `end` on the live group that exceeds `largest.object` or asks for the whole open group `object == 0` down to `Largest Object`).
  - When the fetched group is open and live (`track.is_live()`, `key == latest`), answer immediately up to the capped `Largest Object` with `end_of_track: false` and no draft-23 `EndOfGroup` marker:
    - Draft-18: `FETCH_OK.end_location = { key, largest.object + 1 }` (exclusive).
    - Draft-20/22: `FETCH_OK.end_location = { key, largest.object }` (inclusive).
    - Draft-23: `REQUEST_OK` includes `LARGEST_OBJECT = { key, largest.object }`.
  - Keep existing behavior for:
    - `Start > Largest Object` (`INVALID_RANGE` when the group is held, `DOES_NOT_EXIST` when past every held group).
    - An older, non-live group still arriving (`key < latest`): wait for it to finish as `a_standalone_fetch_waits_for_an_older_group_to_finish` tests.
    - A fetch-only / idle copy with no known `Largest Object`: relative filters stay refused (`NOT_SUPPORTED`).
    - Draft-23 estimated `Largest Object` behind a hole: keep refusing a start or cap past the proven ID (`proven_end`).
- **Subscriber (`rs/moq-net/src/ietf/subscriber.rs`):**
  - Do not falsely mark a group finished when a whole-group `FETCH` was truncated at `Largest Object`:
    - Draft-18: when requesting `{G, 0}..{G, 0}` and `FETCH_OK.end_location` has `object != 0` without `end_of_track`, the group is incomplete; abort/refuse rather than calling `producer.finish()`.
    - Draft-23: when `REQUEST_OK` carries `LARGEST_OBJECT` for the group and the fetch stream ends without `EndOfGroup`/`EndOfTrack`, the group is incomplete; abort/refuse rather than calling `producer.finish()`.
    - For a live group whose front was shed (flights over `moq-transport`), refuse live-group flight replay on the subscriber/fill side (or keep `flights.rs` refusing it without sending a whole-group `FETCH` that draft-20/22 cannot tell from a finished group), and update `rs/moq-net/tests/integration/flights.rs` and `rs/moq-net/src/session/tests.rs` to reflect the new rule.
- **Docs & tests:**
  - Update `doc/concept/standard.md` ("History is served one group at a time") to state that a `FETCH` of an open live group is capped at `Largest Object` while an older arriving group waits to finish.
  - Add unit tests in `rs/moq-net/src/ietf/publisher.rs` covering draft-18, 20, 22, and 23 `FETCH` of an open live group for `Relative(1)`, `Absolute { end: None }`, `Unfiltered` (group 0), whole-group `{G, 0}..{G, 0}`, and past-edge `{G, 0}..{G, 100}`, verifying exact `FETCH_OK`/`REQUEST_OK` bounds, absence of `EndOfGroup` on draft-23, and streamed objects `0..=Largest`.
  - Add subscriber unit tests verifying draft-18 and draft-23 truncated whole-group `FETCH` responses do not mark the group finished.
  - Run `just test interop --all`.

Public API: none. Wire: none (conforms to existing moq-transport drafts 18, 20, 22, and 23).

## Related

- [Restore single-group moq-transport FETCH serving in js/net](/quest/m3/ietf-js-fetch.md) - mirrors these exact single-group rules in JavaScript
- [A relay answers a range FETCH by its upstream source](/quest/m3/ietf-range-fetch.md) - extends Rust relay FETCH to multi-group ranges with the same `Largest Object` cap
- [Unbounded groups](/quest/m3/unbounded-groups/README.md) - recorded the 2026-11-05 live-group refusal that this supersedes
