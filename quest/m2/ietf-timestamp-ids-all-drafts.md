# [M] Use moq-timestamp Object IDs across all moq-transport drafts

## Goal

Every supported `moq-transport` draft (18, 20, 22, and 23) in Rust (`rs/moq-net`) and JavaScript (`js/net`) uses uniform `moq-timestamp-03` (`ID_TIMESCALE` `0x40B70`, sparse timestamp Object IDs, and `TIMESTAMP_TIE` `0x40B72`) on timed tracks, deleting the temporary `0x08` legacy timescale and dense-ordinal migration shim before the `0.22.0` cut so Group IDs and Object IDs never diverge across draft versions and `0x08` passes through opaquely as LOC's `TIMESCALE` on every draft.

## Plan

Decided 2026-12-04 (maintainer, during `/quest-plan` review of [moq-dev/moq#10630](https://github.com/moq-dev/moq/pull/10630)): ✅ place this quest in `m2` (gating `0.22.0`) and explicitly drop `moq-net-v0.3.24` draft-18..22 legacy-`0x08` rolling-upgrade interop (nobody uses the legacy `0x08` TIMESCALE shim), deleting the `timestamp_object_ids()` / `hasTimestampObjectIds()` temporary migration shim and legacy `0x08` timescale encoding across Rust and JavaScript so `0.22.0` itself ships uniform `moq-timestamp-03` Object IDs on drafts 18, 20, 22, and 23, `0.22.0 -> 0.22.1` patch rollouts stay wire-compatible, and [ietf-range-fetch](/quest/m3/ietf-range-fetch.md) requires it without needing cross-draft Object ID translation (rejected: shipping a wire break in `0.22.1`; deferring to `0.23.0` and translating Object IDs in `ietf-range-fetch`; adding temporary `SETUP` negotiation for `0x08` fallback).

### Implementation

- **Rust (`rs/moq-net`):**
  - Remove `Version::timestamp_object_ids` (`rs/moq-net/src/ietf/version.rs:37-43`) and `LEGACY_TIMESCALE` (`0x08`) handling in `rs/moq-net/src/ietf/properties.rs`, always encoding/decoding `ID_TIMESCALE` (`0x40B70`) and leaving `0x08` opaque (LOC's `TIMESCALE`) on drafts 18, 20, 22, and 23.
  - Update `rs/moq-net/src/lite/ietf.rs` `TRACK_PROPERTIES` decoding/forwarding (and its tests) so `0x08` can pass through as an opaque LOC `TIMESCALE` entry from draft-18..22 sources across `moq-lite-07` hops as well as draft-23.
  - Simplify `rs/moq-net/src/ietf/publisher.rs` and `rs/moq-net/src/ietf/subscriber.rs` so every timed track uses `moq-timestamp-03` Object IDs regardless of draft version: remove the `0x08`/`0x40B70` cross-draft stripping shim in `publisher.rs:113-125`, and collapse dual-mode (`same_mode`, `track_reported_same_mode`, `group_relayed_same_mode`, `Info::timestamp_ids` / `group::Consumer::timestamp_ids` version-split branches in `model/track.rs` and `model/group.rs`) wherever they only existed to bridge dense-ordinal draft-18..22 hops and sparse-timestamp draft-23 hops.
- **JavaScript (`js/net`):**
  - Remove `hasTimestampObjectIds` (`js/net/src/ietf/version.ts:73-83`) and `LEGACY_TIMESCALE` (`0x08`) in `js/net/src/ietf/properties.ts`, always using `ID_TIMESCALE` (`0x40B70`) and timestamp Object IDs on timed tracks across drafts 18, 20, 22, and 23 (`js/net/src/ietf/publisher.ts`, `js/net/src/ietf/subscriber.ts`).
- **Drafts, docs, & tests:**
  - Update `drafts/draft-lcurley-moq-ietf.md` (allowing opaque `0x08` in `TRACK_PROPERTIES` from any `moq-transport` draft) and `doc/concept/standard.md` ("Timing") and any draft-23-only comments/docs to note that `ID_TIMESCALE` (`0x40B70`), sparse timestamp Object IDs, and `TIMESTAMP_TIE` (`0x40B72`) apply on every supported `moq-transport` draft (18, 20, 22, and 23), with `0x08` always passing through as LOC's `TIMESCALE`.
  - Update Rust (`rs/moq-net/src/ietf/{properties,publisher,subscriber}.rs`, `rs/moq-net/src/lite/ietf.rs`) and JS (`js/net/src/ietf/{properties,publisher,subscriber,draft23}.test.ts`) tests that asserted legacy `0x08` or dense ordinals on drafts 18..22, consolidating per-version API tests into uniform cross-version tests parameterized across drafts 18, 20, 22, and 23 (including through intermediate relays and mixed-version hops verifying timestamps round-trip identically and `0x08` passes through opaquely).
  - Run `just test interop --all`.

Public API: none. Wire: switches timed tracks on `moq-transport` drafts 18, 20, and 22 from the temporary legacy `0x08` + dense-ordinal shim to `moq-timestamp-03` (`ID_TIMESCALE` `0x40B70` + sparse timestamp Object IDs + `TIMESTAMP_TIE` `0x40B72`), matching draft 23 (explicitly dropping `0.3.24` legacy-`0x08` rolling-upgrade interop before `0.22.0`).

## Related

- [A relay answers a range FETCH by its upstream source](/quest/m3/ietf-range-fetch.md) - requires this so mixed-draft relay proxying shares one Object ID space across all `moq-transport` drafts
- [Cap live-group moq-transport FETCH at Largest Object](/quest/m3/ietf-live-fetch-cap.md) - single-group live-group `FETCH` capping in Rust
- [Restore single-group moq-transport FETCH serving in js/net](/quest/m3/ietf-js-fetch.md) - single-group `FETCH` serving in JavaScript
