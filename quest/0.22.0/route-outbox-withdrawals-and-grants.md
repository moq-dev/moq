# [M] Preserve same-epoch scoped withdrawals and bound grant-change snapshots in kixel-net Outbox

## Goal

`kixel-net`'s `Outbox` preserves scoped/endpoint withdrawals when a broadcast is withdrawn and reannounced within the same epoch, and keeps queued route snapshots bounded even when a session's auth grant changes repeatedly while the peer is slow to drain its announce stream. No public API or wire change.

## Plan

Follow-up fixes for [moq-dev/moq#11413](https://github.com/moq-dev/moq/pull/11413) (surfaced during review of the `release` backport [moq-dev/moq#11475](https://github.com/moq-dev/moq/pull/11475)):

- **Preserve same-epoch scoped withdrawals (`rs/kixel-net/src/route/node/outbox.rs`)**: `Epoch::announce` currently removes any pending entry in `self.depart` when `Change::Live(claim)` arrives in the same epoch, silently dropping a withdrawal (`Change::Ended` or `Change::Lost`) for a broadcast the peer already held. Preserve the withdrawal before the replacement arrival when the peer held the claim (mirroring how `Route::Reset` sends `End` before `Offer` for routing origins), so peers observe ends and unavailable transitions accurately.
- **Bound queued snapshots across repeated grant changes (`rs/kixel-net/src/route/node/outbox.rs`)**: `Outbox::open()` appends a new `Epoch` whenever the back epoch has a marker (`Marker::Edited` / `Marker::Synced`), so repeated session grant changes (e.g., `renarrow` in `rs/moq-net/src/lite/publisher/routed.rs` queueing `Msg::Ask(edit)` -> `Msg::Edited` + snapshot) while a peer is slow to drain accumulate unbounded `Epoch` snapshots in `self.epochs`. Compact/supersede stale queued snapshots across grant-change markers (especially across `Marker::Edited { cleared: true }` and overwritten prefix snapshots) while preserving the exact `Edited`/`Synced` marker sequence the peer's state machine expects, so `Outbox::pending()` stays bounded by live state plus pending markers.
- Add unit and property tests in `rs/kixel-net/src/route/node/outbox/tests.rs` (and `rs/moq-net` `route_backpressure` if relevant) proving: (1) a held scoped broadcast withdrawn (`Ended` / `Lost`) and reannounced in the same epoch delivers its withdrawal before the new claim, and (2) repeated grant changes while a peer does not drain keep `Outbox` memory bounded without dropping required `Edited`/`Synced` responses.
- Patch-safe for `0.22.0`; verify `just api-diff --deny` is clean.

## Closes

- [#11482](https://github.com/moq-dev/moq/issues/11482)
