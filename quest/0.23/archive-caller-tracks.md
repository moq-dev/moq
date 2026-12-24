# [S] Accept caller-supplied track listings on moq_archive::Producer

## Goal

Let Rust embedders opt a `moq_archive::Producer` out of `broadcast.tracks()` and supply dynamic added and removed track names (with optional `moq_net::track::Info`) through an additive handle on `Producer`, so broadcasts from publishers on links without `TRACKS` (`moq-lite-06` and older, or any `moq-transport` version) can be archived directly without republishing tracks in process or adding catalog parsing to `moq-archive`.

## Plan

Decided 2026-12-23 (maintainer, `/quest-import` of [moq-dev/moq#13285](https://github.com/moq-dev/moq/issues/13285)):
- ✅ Keep a single `Producer::new(store, broadcast, config)` constructor and keep `producer::Config` pure `Clone + Debug` plain data; add a `Producer::tracks(&mut self) -> Tracks` handle method (mirroring `Producer::finisher(&self) -> Finisher`) that opts out of `broadcast.tracks()` and lets callers add/remove stream track names with optional `moq_net::track::Info`, keeping catalog parsing strictly out of `moq-archive` (rejected: adding a second `Producer` constructor; placing a stream or callback inside `Config`; taking a generic `futures::Stream` via `with_tracks(...)` instead of a concrete handle; parsing hang or MSF catalogs inside `moq-archive`).

Implementation:
1. **Additive `producer::Tracks` handle (`rs/moq-archive/src/producer/mod.rs`):**
   - Keep `Producer::new(store, broadcast, config)` and `Config` unchanged.
   - Add `pub fn tracks(&mut self) -> Tracks` on `Producer<S>` and export `producer::Tracks` (`Clone + Send + Sync`), usable from sync or async code before or while `Producer::run` executes. Calling `tracks()` switches the `Producer` from `shared.broadcast.tracks()` to the caller-supplied listing (repeated calls before `run()` while a handle is alive share the same feed; dropping every `Tracks` handle before `run()` keeps the opt-out and closes the feed rather than falling back to `broadcast.tracks()`).
   - Provide methods on `Tracks`:
     - `pub fn add(&self, name: impl Into<String>, info: impl Into<Option<moq_net::track::Info>>)`: add a stream track to record. Calling `add` while a run for `name` is pending or actively subscribed is a no-op (safe for callers iterating catalog snapshots), calling `add` when the track is idle starts a new run (recovering from a refused subscribe or a track recreated under the same name), and `remove` followed by `add` cancels the old run and starts a new subscription. `info` is optional because `Track::run` records `subscriber.info()` whenever subscribe succeeds and calls `Track::properties` with the listing `Info` only as a fallback when subscribe is refused.
     - `pub fn remove(&self, name: &str)`: remove a track from the active set, canceling any pending `add` or active subscription/group-read loop for that track (flushing frames and skips read so far without fabricating a clean `end` marker, while keeping any clean `end` an earlier finished run already recorded). A subsequent `add` for the same name resumes from its stored position.
     - `pub fn close(self)` (and `Drop` on the last `Tracks` handle): end the caller-supplied listing so no more tracks are added, draining queued `add` events first and letting active track recorders finish recording until their upstream subscriptions end (or `Finisher::finish` fires), then writing `<track>/end` and `.end`. This supports both dynamic catalog watchers and static track lists (`add` all names, then `close()` or drop).
   - Store pending caller-supplied updates in a single lock-guarded map keyed by track name so repeated `add`/`remove` churn coalesces in place (`add` then `remove` before poll cancels; `remove` then `add` on a track coalesces into a distinct re-add state, mirroring `moq-net`'s `Pending::Readd`, so the old run is still canceled before starting the new subscription) and state stays bounded by distinct track names.
2. **Per-track cancellation and optional `Info` (`rs/moq-archive/src/producer/mod.rs`, `rs/moq-archive/src/producer/track.rs`):**
   - Replace the per-track `kio::Queue<moq_net::track::Info>` with a single-lock per-track control state carrying `pending: Option<(u64, Option<moq_net::track::Info>)>`, a monotonic `cancel_before: u64`, and `closed: bool`:
     - Default `broadcast.tracks()` mode pushes `Some(info)` and sets `closed = true` on listing end without advancing `cancel_before`, preserving existing behavior unchanged.
     - `Tracks::remove` (and a coalesced re-add) advances `cancel_before` and clears or replaces `pending`: an active `Track::run` whose generation is below `cancel_before` wakes in both the `subscribe` wait and the group-read loop, flushes buffered frames and skips (`close()`, `flush_skips()`, `write()`), leaves `end = None` (or keeps `self.end` if canceled before `subscribe` succeeded), and returns to `idle`. Removing a track that is already `idle` after a clean finish leaves `self.end` intact.
     - `Tracks::close` / `Drop` sets `closed = true` without clearing `pending` or advancing `cancel_before`, so `idle` drains any pending `add` before exiting.
   - Update `Track::run` on refused `subscribe`: call `self.properties(info).await?` only when `info` is `Some(info)`. When `info` is `None`, skip writing `.info` and return `Ok(self.end)` so an unstored track stays absent (`held: None`) and a resumed track keeps its stored `.info` and `end`.
3. **Broadcast lifecycle and `Finisher` parity (`rs/moq-archive/src/producer/mod.rs`):**
   - When `producer.tracks()` was called, `Producer::run` never calls `shared.broadcast.tracks()`.
   - At `Producer::run` startup, if `shared.broadcast.is_closed()`: when `shared.finishing()` is true, seal stored tracks and return `Ok(())` (matching the existing refused-listing finish path in `Producer::run`); otherwise return `Err(Error::Source(...))` instead of writing `.end` on an already-closed broadcast.
   - While running with caller-supplied tracks, poll `shared.broadcast.poll_closed(waiter)` after draining pending `Tracks` events: when the broadcast closes, end the listing just like `broadcast.tracks()` returning `Ok(None)` so `Producer::run` drains active recorders and writes markers without hanging if the caller still holds `Tracks`.
   - `Finisher::finish()` behaves identically to `broadcast.tracks()` (stops the listing, stops active recorders cleanly, seals stored/resumed tracks, and writes `.end` unless the prefix is empty).
4. **Docs:** Update module docs in `rs/moq-archive/src/producer/mod.rs`, `rs/moq-archive/README.md`, and `doc/concept/archives.md` to note caller-supplied tracks for publishers without `TRACKS`. Keep `moq-archive` free of any catalog crate dependency (`hang`, `moq-msf`).
5. **Tests (`rs/moq-archive/src/producer/tests.rs`):**
   - Archiving a broadcast whose `TRACKS` listing is refused (both via `broadcast.requests().lister()` with `lister.abort(NotFound)` and over a loopback `moq-lite-06` or `moq-transport` session via `moq-tokio`), proving `Producer::run` records and replays all supplied tracks without calling `broadcast.tracks()`.
   - Dynamic `add` and `remove`: adding a track mid-recording; removing an active track mid-stream cancels its subscription, flushes buffered frames, and writes no fabricated clean `end`; removing a track already cleanly finished preserves its clean `end`; `add` then `remove` before subscribe never subscribes; re-adding a removed track resumes cleanly without duplicate groups; duplicate `add` for an active track is idempotent.
   - Optional `Info` on refused subscribe: `None` leaves no `.info` on an unstored track and preserves stored `.info`/`end` on a resumed track; `Some(info)` stores/validates `.info`; successful subscribe always uses `subscriber.info()`.
   - Sealing and lifecycle: static track list (`add` then `close()` / drop) drains active tracks to completion and writes `<track>/end` and `.end`; `broadcast.close()` while `Tracks` is held drains and seals without hanging; `Finisher::finish()` mid-group, on an empty prefix, and on an already-closed broadcast with resumed tracks seals identically to `broadcast.tracks()`.
6. Verify with `quest gate just ci origin/main`.

Public API: additive (`moq_archive::producer::Tracks` and `moq_archive::Producer::tracks`; scheduled in `0.23` alongside `/quest/0.23/archive-producer-summary.md` since both modify `Producer::run()`). Wire: none.

## Related

- [Return an opaque Summary of track end positions from moq_archive::Producer::run](/quest/0.23/archive-producer-summary.md) - both edit `Producer::run()` in `rs/moq-archive/src/producer/mod.rs`

## Closes

- [#13285](https://github.com/moq-dev/moq/issues/13285)
