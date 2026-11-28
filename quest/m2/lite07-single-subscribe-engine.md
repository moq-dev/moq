# [M] Route every lite-07 SUBSCRIBE through TrackRun

## Goal

Every lite-07 `SUBSCRIBE` (with or without an immediate subscriber `FIN`) runs through `TrackRun` in both Rust (`rs/moq-net`) and JS (`js/net`), with no separate `OneShotFetch` / `#serveOneShotFetch` engine, so wire semantics never race on `FIN` arrival, Rust and JS agree on `Largest`, and `Range` policy (`max_age`, `min_age`, and per-range priority/order) applies uniformly.

## Plan

Decided 2026-11-28 (maintainer, `/quest-plan` of the pre-0.22 design-gate audit):
- ✅ Delete `OneShotFetch` and route every lite-07 `SUBSCRIBE` through `TrackRun` (rejected: keeping immediate `NOT_FOUND` on unproduced one-shot fetches via a separate explicit wire rule).

Caused by [moq-dev/moq#9687](https://github.com/moq-dev/moq/pull/9687) (which kept a dual engine despite an Opus high finding). Its other finding, `Recover::poll` ignoring expiry while a parked track restages, lands with [moq-dev/moq#9873](https://github.com/moq-dev/moq/pull/9873), which rewrote this quest.

Found 2026-11-28 while implementing the rerouting (pushed to [moq-dev/moq#9873](https://github.com/moq-dev/moq/pull/9873) and reverted there before it landed): the deletion alone is not enough, because `OneShotFetch` reads the model through `fetch_range` while `TrackRun` reads it through `track.subscribe`, and those differ in three ways the tests pin down:
- A relay's copy opens an upstream `SUBSCRIBE` for any subscription demand, even a bounded range it holds whole. In `fetch_fanout::sequential_viewers_share_the_relays_fetched_groups`, 64 viewers fetching a cached group sent 64 upstream `SUBSCRIBE`s per group instead of 1. The IETF subscriber already avoids this with `wants_feed` and `set_unfed` (`rs/moq-net/src/ietf/subscriber.rs`); the lite subscriber (`begin_subscription` in `rs/moq-net/src/lite/subscriber.rs`) has no equivalent.
- A subscription never asks the fill handler for a group above the newest one produced (`model/track/miss.rs`), so a fetch of such a group waits for live production. The interop replacement round (`test/interop/clients/js-native/replace.ts`, `missing-group-fetch`) and `waiting_time_start`, `fetch_pipeline`, `remove_fetch`, `subscription_end_integrity`, `untimed`, and `fetch_cancel` integration tests rely on the fill handler serving it.
- A history fetch registers subscription demand an origin's producer sees (`track.subscription()`), which `fetch_only` and `remove_fetch` assert never happens.

The draft already describes the single engine: a subscriber `FIN` only ends updates, and `SUBSCRIBE` + `FIN` is a one-round-trip bounded `SUBSCRIBE` (`drafts/draft-lcurley-moq-lite.md`, Subscribe Stream).

1. **Delete `OneShotFetch` / `#serveOneShotFetch`:**
   - In Rust (`rs/moq-net/src/lite/publisher.rs`), delete `OneShotFetch`, `PendingOneShot`, `OneShotRequest`, `single_group_position`, the `peer_fin` argument of `Request::start`, and `track::Consumer::live_edge`; route every lite-07 `SUBSCRIBE` through `TrackRun`, which already handles `peer_fin` and bounded completion.
   - In JS (`js/net/src/lite/publisher.ts`), delete `#serveOneShotFetch` (which also diverged by hardcoding `largest: "unknown"` while Rust sent `track.live_edge()`).
   - Update any tests expecting immediate `NOT_FOUND` for an unproduced one-shot group on a track with no fill handler to match normal bounded `SUBSCRIBE` (waiting until `SUBSCRIBE_END` or explicit `SKIP`/`NOT_FOUND` from a fill handler), and verify `drafts/draft-lcurley-moq-lite.md` matches.
2. **Whatever the decision under Waiting adds.**

Tests: Rust and JS unit tests verifying `SUBSCRIBE` + same-packet `FIN` and `SUBSCRIBE` + delayed `FIN` produce identical wire responses (`Largest`, `SUBSCRIBE_START`, `Range` policy, and delivery/end). Keep `fetch_fanout` at one upstream request per group. Run `just test interop --all`.

Public API: none. Wire: eliminates a lite-07-wip `FIN` timing race and Rust/JS `Largest` divergence before `lite-07` freezes.

## Waiting

- Maintainer: Deleting `OneShotFetch` makes every lite-07 fetch a plain bounded subscription, which costs relay fan-out (one upstream `SUBSCRIBE` per viewer fetch of a cached group, measured 64x) and stops fetches of a group above the live edge from reaching the publisher's fill handler (breaking the interop replacement round's `missing-group-fetch`). How should the quest keep fetches cheap?
  - Single engine plus history serving (Recommended) - keep the decision and the draft as written; port the IETF subscriber's `wants_feed` / `set_unfed` to lite relay copies so a bounded read of history is served from cache and fills without an upstream `SUBSCRIBE` (helping every bounded history `SUBSCRIBE`, not only fetches); a fetch above the live edge waits for live production like any `SUBSCRIBE`, so the interop replacement round and about 11 Rust integration tests change; grows the quest to L
  - Explicit fetch intent on the wire - add a `SUBSCRIBE` field marking a read served from what the publisher holds or can fill now, so the engine is picked from the first message instead of `FIN` timing; keeps fills above the live edge, relay dedup, and no producer-visible demand at M size, but keeps two engines and re-adds a FETCH-like mode the lite-07 redesign removed

## Related

- The lite-07 subscribe and fetch redesign (finished with [moq-dev/moq#9719](https://github.com/moq-dev/moq/pull/9719)) - shares `TrackRun` range policy handling
