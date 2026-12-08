# [S] Re-rank receive streams when subscription priority or group order changes

## Goal

When a subscriber updates a subscription's priority or group order (via `SUBSCRIBE_UPDATE`), `moq-net` re-ranks any in-flight receive streams belonging to that subscription instead of keeping the stale rank computed when the stream header first decoded, so stuck-window receive-credit eviction always reflects current subscription preferences.

## Plan

Decided 2026-12-07 (maintainer, `/quest-plan`): ✅ split receive-stream re-ranking out of [broadcast fairness](/quest/m5/broadcast-fairness.md) into this standalone `[S]` `0.24.0` quest because it requires neither broadcast/tenant fairness nor auth tenant identities.

Scope:
- Update `rs/moq-net` (`src/priority.rs` and `lite/subscriber.rs` / `ietf/subscriber.rs`) to update active receive-stream lease ranks on `SUBSCRIBE_UPDATE` priority or group-order changes.
- Add a unit/integration test proving a priority or group-order update moves an already-ranked in-flight receive stream ahead of or behind competing streams under receive-window pressure.

Public API: none. Wire: none.
