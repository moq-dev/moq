# [S] Cap live-group moq-transport FETCH at Largest Object

## Goal

A Rust `moq-transport` publisher caps open live-group single-group `FETCH`es at `Largest Object` per spec on draft 18 and draft 23 (and caps implicit-`Largest` filters like `Relative(1)`, `Absolute { end: None }`, and `Unfiltered` plus bounded ranges `<= Largest` on drafts 20 and 22, while keeping explicit whole-group or past-edge live-group `FETCH`es refused on drafts 20 and 22 where the wire has no `EndOfGroup` marker), while `moq-net`'s `moq-transport` subscriber guards against finishing truncated draft-18/23 responses.

## Plan

Decided 2026-12-04 (maintainer, `/quest-plan` for IETF `FETCH` parity, amended after Round 2 review of [moq-dev/moq#10630](https://github.com/moq-dev/moq/pull/10630)): ✅ cap all open live-group `FETCH`es at `Largest Object` on draft 18 and draft 23 (where the wire distinguishes capped from finished via exclusive `{G, K+1}` vs `{G, 0}` on draft 18 and `EndOfGroup` on draft 23), and on drafts 20 and 22 cap implicit-`Largest` filters (`Relative(1)`, `Absolute { end: None }`, `Unfiltered`, which explicitly request up to `Largest Object` and which `fetch_group()` never sends) and bounded ranges `<= Largest` while keeping explicit whole-group (`Absolute { end: Some({G, None}) }`) and past-edge live-group `FETCH`es refused (`NOT_SUPPORTED`), partially superseding the 2026-11-05 refusal in [unbounded-groups](/quest/m3/unbounded-groups/README.md) (rejected: capping explicit whole-group live `FETCH`es on drafts 20 and 22 with a subscriber bounded-`SUBSCRIBE` fallback; keeping implicit-`Largest` filters refused on live groups; placing in `m0` or `m2`).

### Root causes

1. In `rs/moq-net/src/ietf/publisher.rs`, `PrepareFetch::judge` leaves `range.end = Location { group: largest.group, object: 0 }` (whole group) for draft-20/22/23 filtered `FETCH`es with no explicit end (`Filter::Relative(1)`, `Filter::Absolute { end: None }`, `Filter::Unfiltered`), which `poll_settle` then rejects on an open live group with `NOT_SUPPORTED ("FETCH of a live group must end below its live edge")`. Existing tests missed this because `publish_pairs` finishes every group before fetching.
2. In `poll_settle` (`rs/moq-net/src/ietf/publisher.rs`), any non-joining `FETCH` on the open live group (`track.is_live()` and `key >= latest`) whose requested end reaches past the group's current edge is refused with `NOT_SUPPORTED`, even on drafts 18 and 23 where the wire distinguishes a capped reply from a finished group, and even for draft-20/22 `largest_filter` requests that explicitly ask up to `Largest Object`.

### Implementation

- **Publisher (`rs/moq-net/src/ietf/publisher.rs`):**
  - Keep the whole-group bound (`object: 0`) through `PrepareFetch::judge` for `largest_filter` and whole-group requests, and apply the `Largest Object` cap inside `poll_settle` **only** once `group.poll_closed` is `Pending` and the requested group is still the open live group (`track.is_live()` and `track.latest_key().is_none_or(|latest| key >= latest)`). This guarantees that an older group still holding `Largest Object` (after a newer group was created with no objects yet) waits to finish instead of being truncated mid-group.
  - Inside `poll_settle`, when the requested group is open and still live and its requested end reaches past the live edge (`until` is `None` or `until > edge`):
    - **Draft-18, draft-23, or any draft-20/22 `largest_filter` (`Relative(1)`, `Absolute { end: None }`, `Unfiltered`):** cap immediately at the live group's current edge (`0..=largest.object`, respecting `proven_end` behind a hole) with `end_of_track: false` and no draft-23 `EndOfGroup` marker:
      - Draft-18: `FETCH_OK.end_location = { key, edge }` (exclusive, i.e. `largest.object + 1`).
      - Draft-20/22 (`largest_filter` or bounded `until <= edge`): `FETCH_OK.end_location = { key, largest.object }` (inclusive).
      - Draft-23: `REQUEST_OK` includes `LARGEST_OBJECT = { key, largest.object }`, and the fetch stream omits `EndOfGroup`/`EndOfTrack`.
    - **Draft-20/22 explicit whole-group (`Absolute { end: Some({G, None}) }`) or explicit past-edge (`end.object > largest.object`):** keep returning `NOT_SUPPORTED ("FETCH of a live group must end below its live edge")`, so a finished latest group on drafts 20 and 22 (such as `moq_transport_relays_a_cold_finished_group` or a finished `catalog.json` snapshot) remains unambiguous on the wire.
  - Send `end_of_track: true` (draft-18..22) or `EndOfTrack` (draft-23) only when the response reaches the final object of a finished track (`!joined && complete && track.final_key() == key + 1`); send draft-23 `EndOfGroup` for other complete groups.
  - Keep existing behavior for:
    - `Start > Largest Object` (`INVALID_RANGE` when the group is held, `DOES_NOT_EXIST` when past every held group).
    - An older, non-live group still arriving (`key < latest`): wait for it to finish as `a_standalone_fetch_waits_for_an_older_group_to_finish` tests.
    - A fetch-only / idle copy with no known `Largest Object`: relative filters stay refused (`NOT_SUPPORTED`).
    - Draft-23 estimated `Largest Object` behind a hole: keep refusing a start or cap past the proven ID (`proven_end`).
- **Subscriber (`rs/moq-net/src/ietf/subscriber.rs`):**
  - Guard whole-group `FETCH` replies on drafts 18 and 23 so a live-capped prefix is never cached as a finished group:
    - **Draft-23:** `EndOfGroup` (`0x80`) or `EndOfTrack` (`0x81`) on the fetch stream proves `G` is complete. If `REQUEST_OK` carried `LARGEST_OBJECT` inside `G` and the stream ends without `EndOfGroup`/`EndOfTrack`, abort/refuse `G` instead of calling `producer.finish()`.
    - **Draft-18:** If `FETCH_OK.end_of_track` is false and `FETCH_OK.end_location.object != 0`, accept `G` as finished only if the same upstream had already reported a strictly later group `> G` **before** this `FETCH` was issued (snapshot before sending the request; if `> G` became known only while the `FETCH` was in flight, discard the response and retry once against the same upstream rather than validating an earlier capped prefix). Otherwise abort/refuse `G` instead of calling `producer.finish()`.
    - **Draft-20 and draft-22:** no subscriber completion heuristic is needed against our publishers because explicit whole-group `FETCH`es of open live groups stay refused on drafts 20 and 22, preserving `flights.rs::moq_transport_refuses_a_replay_of_a_live_group` and `flights.rs::moq_transport_relays_a_cold_finished_group`. Update `flights.rs` and `rs/moq-net/src/session/tests.rs` comments/cases for drafts 18 and 23 as needed.
- **Docs & tests:**
  - Update `doc/concept/standard.md` ("History is served one group at a time") to state the per-draft live-group `FETCH` rule clearly: drafts 18 and 23 cap open live-group `FETCH`es at `Largest Object`; drafts 20 and 22 cap implicit-`Largest` filters and bounded ranges `<= Largest` while refusing explicit whole-group/past-edge live `FETCH`es; older arriving groups wait to finish on every draft.
  - Add unit tests in `rs/moq-net/src/ietf/publisher.rs` covering open live-group `FETCH`es across drafts 18, 20, 22, and 23: `Relative(1)`, `Absolute { end: None }`, and `Unfiltered` (group 0) capped on drafts 20/22/23; whole-group `{G, 0}..{G, 0}` and past-edge `{G, 0}..{G, 100}` capped on drafts 18 and 23 and refused on drafts 20 and 22; absence of `EndOfGroup` on draft-23 live caps; and a regression test where group `G+1` exists with no objects yet while `G` is still open so `Relative(1)` waits for `G` to finish instead of truncating it.
  - Add subscriber unit tests covering draft-18 and draft-23 capped whole-group `FETCH` responses (including the draft-18 race where `G+1` arrives while a capped `FETCH` of `G` is in flight), and keep `flights.rs::moq_transport_relays_a_cold_finished_group` and `moq_transport_refuses_a_replay_of_a_live_group` green.
  - Run `just test interop --all`.

Public API: none. Wire: none (conforms to existing moq-transport drafts 18, 20, 22, and 23).

## Related

- [Restore single-group moq-transport FETCH serving in js/net](/quest/m3/ietf-js-fetch.md) - mirrors these exact single-group rules in JavaScript
- [A relay answers a range FETCH by its upstream source](/quest/m3/ietf-range-fetch.md) - extends Rust relay FETCH to multi-group ranges with the same `Largest Object` cap
- [Unbounded groups](/quest/m3/unbounded-groups/README.md) - recorded the 2026-11-05 live-group refusal that this partially supersedes
