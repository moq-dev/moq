# [S] Store moq-archive track .end markers only for clean End::Finish

## Goal

Remove `End::Abort` (and `End::Error`) from `moq-archive`'s unpublished `.end` format before `0.22.0` publishes it, so a recorded track writes `.end` only when it ends cleanly (`End::Finish(At)`). A track whose producer drops or resets without `finish()` writes no track `.end` file, the broadcast still completes with its own `.end` marker, and replay of a completed archive keeps such dropped tracks readable (using the clean-end workaround at the newest stored group until [non-live-track-retention](/quest/m3/non-live-track-retention.md) switches replay to the real drop state).

Non-goals: changing `moq-net` track retention or switching replay to drop-with-`Requests` (owned by [non-live-track-retention](/quest/m3/non-live-track-retention.md)), or changing `moq-archive`'s `End::Finish(At)` schema.

## Plan

Decided 2026-12-04 (maintainer, `/quest-plan` on track abort semantics before `0.22.0`):
- ✅ **Write `.end` only for clean `End::Finish(At)` in `moq-archive` before `0.22.0` ships `.end` for the first time** (published `moq-archive` `0.0.25` has no `.end` file at all). Under Pole A (ephemeral `Drop` / `close()` with no track abort error code; rejected alternative: Pole B terminal `abort(err)` + `abort_at` with `SUBSCRIBE_END(Group, Error Code)`), an unfinished track simply has no producer anymore and carries no error code to persist on disk. Rejected: writing an error-less `{"incomplete": true}` marker in `.end`; keeping `{"abort": code}` in `0.22.0`.
- `moq-archive` must explicitly support this drop state (a track in a completed archive with no `.end` file):
  - **Producer (`rs/moq-archive/src/producer/`):** delete `End::Abort` / `End::Error` from `rs/moq-archive/src/layout.rs`. When a recorded track ends without `finish()` (or a first run is refused), write no track `.end` file (and keep a refused resume's existing clean `.end` if one was already written, while still deleting a stale `.end` when a later session resumes the track). The broadcast still writes its broadcast-level `.end` once all tracks stop.
  - **Consumer (`rs/moq-archive/src/consumer/`):** when loading a completed archive (broadcast `.end` present), a track with no track `.end` file represents a dropped / unfinished recording. Until [non-live-track-retention](/quest/m3/non-live-track-retention.md) lands in `m3`, replay ends it cleanly one past its newest stored group (same interim behavior [moq-dev/moq#10492](https://github.com/moq-dev/moq/pull/10492) used for `End::Abort`) so every recorded group stays playable in `0.22.0`. Once `m3` lands, replay drops the track producer while keeping its `Requests` fill handler alive.
  - **Docs & tests:** update `doc/concept/archives.md` and `rs/moq-archive` producer/consumer tests to reflect `End::Finish`-only `.end` files and completed archives with unfinished (dropped) tracks.

Public API: none. Format: removes unpublished `End::Abort` from `moq-archive`'s `.end` JSON before `0.22.0` publishes it. Wire: none.

## Waiting

- moq-dev/moq: [moq-dev/moq#10492](https://github.com/moq-dev/moq/pull/10492) merges first, since it touches the same `End` enum and `Live::end` replay code. Check the PR's state.

## Related

- [Delete track and datagram producer abort(err)](/quest/m2/drop-track-abort.md) - sibling `m2` quest making track stops without `finish()` strictly `Drop`-only
- [Keep non-live tracks lookup-able in their broadcast](/quest/m3/non-live-track-retention.md) - switches completed-archive replay of dropped tracks (no `.end`) from the `0.22.0` clean-end workaround to the real drop state
- [A finished archive replay settles when its newest group was dropped](/quest/m3/archive-finish-pruned-newest.md) - sibling `End::Finish` replay settling fix
