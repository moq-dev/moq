# [L] Group flights in @moq/net

## Goal

A `@moq/net` (`js/net/`) reader that reaches a shed or evicted frame on a track with a fill handler (such as a JS relay copy or an archive-backed origin) seamlessly boards a paced flight from upstream and hands over to a faster flight or the live copy once within reach, matching Rust `moq-net` ([moq-dev/moq#7944](https://github.com/moq-dev/moq/pull/7944)). A rider that falls behind its flight's fastest rider boards a new flight of its own rather than failing `Evicted`.

Non-goals: wire changes (reuses `moq-lite-07` one-shot bounded `SUBSCRIBE` with `Position { group, frame }`), byte-offset mid-frame flights, or changing `moq-transport` live-group `FETCH` refusal rules.

Verified by JS unit tests covering late joiner replay and handover to live, joiners within reach sharing one flight, a slow rider falling off a flight onto a new flight, compressed flights starting at frame 0 and skipping ahead, pool pressure shedding a flight, and refusal falling back to refresh or `Evicted`, plus a cross-language interop test (`just test interop --all`) replaying a shed live group through a JS relay hop.

## Plan

Decided 2026-12-06 (maintainer, `/quest-plan`):

- ✅ Track JS flight parity as its own `m3` quest under `quest/m3/unbounded-groups/` rather than folding it into [dynamic-tail](/quest/m3/unbounded-groups/dynamic-tail.md) or dropping it (rejected: leaving `@moq/net` without flights while Rust relays shed aggressively under RAM pressure). [Unbounded groups](/quest/m3/unbounded-groups/README.md) previously noted JS as a separate quest, but none was filed.

Guidance:

- Mirror Rust's flight model (`rs/moq-net/src/model/group.rs` `poll_flown`/`board`/`hand_over`, `rs/moq-net/src/model/track.rs` `ride`/`flights`, and `rs/moq-net/src/model/track/fill.rs` `fly`) in `js/net/src/group.ts`, `js/net/src/track.ts`, and `js/net/src/lite/subscriber.ts`:
  - Track active flight copies per group key alongside the cached copy, pruning dropped flights.
  - When a reader hits a shed or `Evicted` frame (or an evicted partial frame), try boarding an admitting copy (live copy or active flight further along, within dynamic `ADMIT`) before requesting a new flight from the track's fill handler.
  - On each frame boundary while aboard a flight, check handover to any copy further along that admits the reader, dropping the old flight once all riders leave.
  - Coalesce pending flight requests within a nearby frame window (consistent with [dynamic-tail](/quest/m3/unbounded-groups/dynamic-tail.md)), start compressed flights at frame 0 and skip ahead to the rider's frame, and map `Old` flight refusals to `StreamError::Old` while other refusals leave `Evicted` (triggering refresh where opted in).
  - Over `moq-lite-07`, answer flight fills with one-shot bounded `SUBSCRIBE` starting at `Position { group, frame }` + immediate `FIN`, matching Rust's `SubFillRun` (`rs/moq-net/src/lite/subscriber.rs:17472`).

Public API: none. Wire: none.

## Related

- [Unbounded groups](/quest/m3/unbounded-groups/README.md) - parent epic
- [Tiered RAM-governed live-group cache and warm-start head](/quest/m3/unbounded-groups/dynamic-tail.md) - relies on flights to recover Tier 1-3 evictions
- [Idle expiry evicts instead of failing Old](/quest/m3/idle-expiry-evicted.md) - lets idle-expired groups recover through flights
