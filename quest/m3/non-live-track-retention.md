# [L] Keep non-live tracks lookup-able in their broadcast for FETCH and archive replay

## Goal

Keep non-live tracks (both dropped/aborted tracks and dropped `Finished` tracks) lookup-able in their broadcast across Rust `moq-net` and JS `@moq/net` while their broadcast is open and either their cache still holds groups (bounded by pool idle expiry and eviction) or a live `track::Requests` fill handler exists; let `track::Requests` keep serving fills below the drop/abort edge; end bounded `FETCH` / `Position` ranges satisfied below that edge cleanly (`Ok(None)` / `FIN`); retain cached groups on dropped/aborted relay received copies while preserving route-loss failover; keep `TRACKS_FINISH` emitted on `Finished` drop; and switch `moq-archive` replay of unfinished (no-`.end`) tracks in completed archives from the `0.22.0` clean-end workaround to the real drop state.

Non-goals: changing `moq-lite-07` on the wire, making a single `track::Producer` resumable after drop, adding a `track::Aborted` handle, or changing `moq-cli` / `moq-audio` capture reopen behavior.

## Plan

Decided 2026-12-04 (maintainer, `/quest-plan` on track abort semantics and [#10609](https://github.com/moq-dev/moq/issues/10609)):
- ✅ **Model (Pole A, ephemeral drop):** stopping an accepted track without `finish()` means "there is currently no producer", not a terminal errored end (implemented pre-cut in [drop-track-abort](/quest/m2/drop-track-abort.md) and, for the archive `.end` cleanup, folded into [moq-dev/moq#10492](https://github.com/moq-dev/moq/pull/10492)). Rejected alternative kept for the record: **Pole B (keeping `abort(err)` and `abort_at` as a terminal errored end with `SUBSCRIBE_END(Group, Error Code)`)**, which forces three track states (clean terminal, errored terminal, ephemeral crash/drop) and relay error-reconciliation machinery while zero production callers originate a meaningful error code.
- ✅ **Unified non-live retention (both dropped/aborted tracks and dropped `Finished` tracks):** decouple "actively producing" from "lookup-able in `broadcast.tracks`". A published/accepted track whose producer dropped (finished or unfinished) stays lookup-able as a read-only non-live entry while its broadcast is open and either its cache holds groups (reclaimed automatically on idle expiry or pool eviction) or a live `track::Requests` fill handler exists (rejected: aborted tracks only, leaving dropped `Finished` tracks returning `NotFound` mid-broadcast). Unaccepted/refused tracks with 0 cached groups and no `Requests` handler remain immediately reclaimable so refusals never poison a track name. `create_track(name)` / `reserve_track(name)` replaces a non-live entry so a publisher reconnecting under the same name is never blocked.
- ✅ **Backfill (`track::Requests`) below the drop/abort edge:** dropping/aborting a producer freezes its edge (`next_key()` at teardown) and aborts open groups, while `track::Requests` keeps serving fills for groups strictly below that edge (`insert_group_request` accepts them) until the handler drops or the broadcast closes (rejected: RAM cache only, which breaks cold-cache `moq-archive` replay). Relays already exit their own fill loops on `poll_aborted`.
- ✅ **Bounded `FETCH` / `Position` reads below the drop/abort edge:** a bounded range satisfied below the edge returns `Ok(None)` / `FIN` cleanly (fixing `rs/moq-net/src/model/track.rs` `poll_next_in_range` where `cap <= next_key` on a closed aborted/dropped track currently returns the abort error); any range extending past the edge (including live/unbounded `SUBSCRIBE`) drains available groups and then ends with `Error::Dropped` / wire `RESET_STREAM(Cancel)` (or the received copy's wire reset error) (rejected: always ending every read of a dropped/aborted track with an error).
- ✅ **Relay received copies:** retain cached groups on dropped/aborted received copies for bounded `FETCH`es until cache expiry, while keeping route-loss failover in `front.rs` / `resume.rs` for live subscriptions and never caching zero-group refusals (rejected: local / origin tracks only).
- ✅ **`TRACKS_FINISH` timing:** keep `TRACKS_FINISH` emitted when `track::Finished` drops, so completed archives and `moq_mux::Linger` broadcasts keep advertising finished tracks in `TRACKS` to late discoverers, while dropping `Finished` mid-broadcast emits `TRACKS_FINISH` and leaves cached groups fetchable until expiry (rejected: emitting `TRACKS_FINISH` immediately on `finish()`).
- ✅ **`moq-archive` drop-state replay:** in a completed archive (broadcast `.end` present), a track with no track `.end` file (unfinished / dropped when recorded, from the archive `.end` cleanup folded into [moq-dev/moq#10492](https://github.com/moq-dev/moq/pull/10492)) drops its `track::Producer` after pushing its newest stored group while keeping its `track::Requests` fill handler alive until the broadcast closes. Plain `Drop` renews a track a reader still wants while `Requests` lives (`Alive::drop`), so replay ends it through whichever non-renewing end [drop-track-abort](/quest/m2/drop-track-abort.md) settles, never handing the reader a renewal. The fill cutoff comes from the archive's stored replay position (its newest stored group), not `next_key()`, which stays `0` on a cold open whose newest group lost frame 0 and would reject every historical fill. Unfinished tracks stay listed (`TracksEvent::Added`, `TRACKS`) while their replay handlers serve them, so a late recorder re-exporting the broadcast still sees them. Bounded `FETCH`es below the newest stored group finish cleanly (`Ok(None)` / `FIN`), while live reads drain the stored groups and then see `Dropped` / `Cancel` instead of a forged clean `SUBSCRIBE_END`.
- Mirror all non-live retention, `Requests` backfill, bounded `FETCH`, and relay received-copy retention semantics in JS `@moq/net`.

Public API: none (behavior only). Wire: none.

## Required

- [Delete track and datagram producer abort(err)](/quest/m2/drop-track-abort.md) - establishes the ephemeral `Drop`-only track model this retention builds on

## Closes

- [#10609](https://github.com/moq-dev/moq/issues/10609)

## Related

- [A track's fill handler ends when nothing can ask it for a fill again](/quest/m3/fill-handler-end.md) - broadcast close ends remaining `track::Requests` fill handlers cleanly, bounding how long a store/archive fill handler keeps a non-live track alive
- [A finished archive replay settles when its newest group was dropped](/quest/m3/archive-finish-pruned-newest.md) - sibling `moq-archive` replay settling for `End::Finish`
