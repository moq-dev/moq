# [M] Restore single-group moq-transport FETCH serving in js/net

## Goal

A JavaScript `moq-transport` publisher (`js/net`, powering `@moq/publish`) answers single-group `FETCH` requests (draft-18 relative/absolute joining and standalone, draft-20/22/23 filtered) with the same rules as Rust, including per-draft live-group `Largest Object` capping and retaining cleanly finished draft-18 joins past `PUBLISH_DONE`, so browser/JS publishers work behind pass-through IETF relays without waiting for the next group.

## Plan

Decided 2026-12-04 (maintainer, `/quest-plan` for IETF `FETCH` parity after a user report against Cloudflare's pass-through `FETCH` relay, amended after Round 2 review of [moq-dev/moq#10630](https://github.com/moq-dev/moq/pull/10630)): ✅ restore single-group `moq-transport` `FETCH` serving in `js/net` matching Rust's single-group rules (including [ietf-live-fetch-cap](/quest/m3/ietf-live-fetch-cap.md)'s per-draft live-group capping), mirror Rust's post-`PUBLISH_DONE` draft-18 join retention and head pin in JS, and place in `m3` (rejected: keeping JS `FETCH` refused; capping explicit whole-group live `FETCH`es on drafts 20 and 22 with a subscriber bounded-`SUBSCRIBE` fallback; active-only draft-18 joins without post-`PUBLISH_DONE` retention; gating `0.22.0` in `m0`/`m2`; backporting to `release`).

Culprit PR: [moq-dev/moq#8445](https://github.com/moq-dev/moq/pull/8445) (`116a3d9cdd`), which removed JS `moq-transport` `FETCH` serving (and deleted `quest/m3/ietf-js-joining-fetch.md`) under the premise that a browser publisher had no `FETCH` callers. A pass-through IETF relay (like Cloudflare) forwards a second viewer's `FETCH` directly to the JS publisher when the relay already holds an upstream `SUBSCRIBE`, which currently fails with `NOT_SUPPORTED` (`js/net/src/ietf/connection.ts:413-419`). Inspect `116a3d9cdd^` as reference for what existed, adapting it to the current `js/net` track/group model rather than reverting blindly.

### Implementation

- **Dispatch (`js/net/src/ietf/connection.ts`):**
  - Route `Fetch.id` to `this.#publisher.runFetch(msg, stream)` instead of `#refuseUnsupported`.
- **Publisher `FETCH` serving (`js/net/src/ietf/publisher.ts`):**
  - Implement single-group `FETCH` matching Rust's rules settled in [ietf-live-fetch-cap](/quest/m3/ietf-live-fetch-cap.md):
    - Draft-18 `RelativeJoining` (`offset: 0` only; `offset > 0` refused `NOT_SUPPORTED`) and `AbsoluteJoining` (for the joined group; past it `INVALID_RANGE`, before it `NOT_SUPPORTED`).
    - Draft-18 `Standalone` (1 group) and draft-20/22/23 `Filtered` (1 group, including `Relative(1)`, `Absolute`, `Unfiltered` when single-group; multi-group refused `NOT_SUPPORTED`, range filters refused `INVALID_FILTER`, `Start > Largest` refused `INVALID_RANGE` when held or `DOES_NOT_EXIST` when past).
    - Enforce namespace reservation checks, publish grant checks (and mid-stream revocation/narrowing), `INCLUDE_PROPERTIES`, and `FILL_TIMEOUT` (accepted and ignored).
    - Match Rust's per-draft live-group `poll_settle` rule: keep the whole-group bound through filter resolution and apply the `Largest Object` cap only once the requested group is confirmed open and still the live group (`key >= latest`): cap all open live-group `FETCH`es on draft 18 and draft 23 (draft-18 exclusive `endLocation`, draft-23 `REQUEST_OK` with `LARGEST_OBJECT` and no `EndOfGroup`); on drafts 20 and 22, cap implicit-`Largest` filters (`Relative(1)`, `Absolute { end: None }`, `Unfiltered`) and bounded ranges `<= Largest` (inclusive `endLocation`), while keeping explicit whole-group (`Absolute { end: Some({G, None}) }`) and past-edge live `FETCH`es refused (`NOT_SUPPORTED`). Send `endOfTrack: true` (draft-18..22) or `EndOfTrack` (draft-23) **only** when the response reaches the final object of a finished track (never for an ordinary finished group on a still-live track); use draft-23 `EndOfGroup` for other complete groups.
    - Reuse existing `Fetch`, `FetchOk`, `FetchHeader` (`js/net/src/ietf/fetch.ts`), `#writeFetchGroup`, and `FetchWriter`, ranking fetch streams by priority and respecting requester cancellation (reset/`STOP_SENDING` cancels; requester `FIN` does not cancel a `FETCH`, matching Rust's `#10347`).
  - **Remove the draft-18 `NextObject` workaround (`js/net/src/ietf/publisher.ts:2855-2857`):**
    - Honor `NextObject` (`{ start: edge.next }`) on draft-18 just like draft-20+ and Rust, now that JS serves draft-18 joining `FETCH`, so a draft-18 subscriber does not receive the current group's head twice. Third-party draft-18 subscribers that omit the joining `FETCH` miss the already-published head and can receive the remaining tail mid-group (accepted; matches Rust and draft-18; update `doc/concept/standard.md`).
  - **Draft-18 join registry + post-`PUBLISH_DONE` retention and head pin:**
    - Register each draft-18 `SUBSCRIBE` at dispatch so a reordered joining `FETCH` waits for it (bounded by timeout), and save the join boundary (`NextObject` + `largest` -> `end = { largest.group, largest.object + 1 }`; empty -> `INVALID_RANGE`; other filters -> `NOT_SUPPORTED`; paused -> `INVALID_RANGE`).
    - When a draft-18 track finishes cleanly (`TRACK_ENDED`), keep the join entry open past `PUBLISH_DONE` and pin the head group in cache until the subscriber closes the `SUBSCRIBE` stream, the session closes, or the grant stops covering the track (mirroring Rust's `Retain` and [ietf-join-pin-head](/quest/m3/ietf-join-pin-head.md)).
- **Subscriber truncation guard (`js/net/src/ietf/range.ts`, `js/net/src/ietf/subscriber.ts`):**
  - Mirror Rust's exact draft-18 and draft-23 guard from [ietf-live-fetch-cap](/quest/m3/ietf-live-fetch-cap.md):
    - Draft-23: require `EndOfGroup`/`EndOfTrack` when `REQUEST_OK` carried `LARGEST_OBJECT` in `G`; otherwise abort/refuse `G`.
    - Draft-18: if `endOfTrack` is false and `endLocation.object !== 0n`, accept `G` as finished only if the same upstream had already reported a strictly later group `> G` **before** this `FETCH` was issued (retrying once if `> G` arrived during the `FETCH`); otherwise abort/refuse `G` instead of calling `finish()`.
- **Docs & tests:**
  - Update `doc/concept/standard.md`, `doc/lib/js/net.md`, `test/interop/README.md`, `test/interop/interop.sh`, and `quest/m3/audit-interop.md` to reflect JS single-group `FETCH` serving and the removed draft-18 `NextObject` workaround.
  - Add unit tests in `js/net/src/ietf/fetch.test.ts` and `js/net/src/ietf/publisher.test.ts` covering draft-18 joining (active, reordered, paused, empty, post-`PUBLISH_DONE` after finish + drop), draft-18 standalone, draft-20/22/23 filtered, per-draft live-group `Largest Object` capping (including `endOfTrack: false` for a completed GOP on a live track, explicit whole-group live refusal on drafts 20 and 22, and an older open group waiting to finish), requester `FIN` not cancelling, grant narrowing, and subscriber truncation guards on drafts 18 and 23 (including the draft-18 in-flight `G+1` race).
  - Add a dedicated integration/interop test that subscribes on draft-18 **before** the JS publisher finishes the track and verifies a joining `FETCH` sent after `PUBLISH_DONE` succeeds, and run `just test interop --all`.

Non-goals: multi-group `FETCH` (owned by [ietf-range-fetch](/quest/m3/ietf-range-fetch.md) in Rust), JS upstream relay proxying, and backporting to `release`.

Public API: none. Wire: none (existing moq-transport messages only).

## Required

- [Cap live-group moq-transport FETCH at Largest Object](/quest/m3/ietf-live-fetch-cap.md) - settles the per-draft live-group capping contract and subscriber truncation guard in Rust first so JS matches it

## Related

- [A relay answers a range FETCH by its upstream source](/quest/m3/ietf-range-fetch.md) - multi-group relay FETCH in Rust
- [A kept draft-18 join pins its head group](/quest/m3/ietf-join-pin-head.md) - Rust counterpart for pinning a kept draft-18 join's head group after quick finish
