# [S] Release retired tracks' cached newest-object bytes during archive refresh

## Goal

`moq-archive` releases retired tracks' cached newest-object payloads (`Newest::bytes`) between refreshes once a track finishes or leaves the broadcast and reads them back from the object store on each `info_refresh` interval, keeping retired tracks alive under per-object lifecycle expiry without holding media payloads in RAM until the recording ends.

Non-goals: removing per-track queue/recorder metadata before the broadcast listing ends, or adding a `PutOptions::extensions` refresh-tagging API on `moq-archive` (downstream storage meters such as `moq.pro#6282` track refreshed keys directly).

## Plan

Decided 2026-12-12 (maintainer, `/quest-import`): ✅ drop cached `Newest::bytes` once a track finishes or leaves the broadcast and re-read from the store on each `info_refresh`, leaving `PutOptions::extensions` refresh tagging out of scope (rejected: adding a `PutOptions::extensions` refresh marker; stopping refresh on retired tracks; keeping retired tracks' newest objects buffered in RAM until recording end).

- Update `rs/moq-archive/src/producer/mod.rs` so `Producer::run` handles `TracksEvent::Removed` and `TracksEvent::Finished` instead of ignoring them in `Event::Listed(Ok(Some(_))) => {}`, signaling the corresponding track task when it retires (and clearing the retired state if a later `TracksEvent::Added` re-adds the same track name so it returns to in-memory caching).
- Update `rs/moq-archive/src/producer/track.rs` so a retired/finished track entering `Track::idle` drops `Newest::bytes` (`None`) while keeping its newest-object key; `refresh()` then reads the object bytes back from the store on each refresh tick (matching the existing resumed-track path where `newest.bytes` is `None`), without caching them back into RAM while retired. Keep live idle tracks (still active in the broadcast, e.g. `catalog.json`) refreshing from memory.
- Update `idle_tracks_outlive_a_lifecycle_rule_while_the_broadcast_is_live` in `rs/moq-archive/src/producer/tests.rs` (from `#11400`) to reflect that retired/finished tracks release cached payloads and re-read on refresh while still surviving lifecycle expiry, and add tests proving retired tracks drop their buffered payloads across churning track names, remain readable, and resume in-memory caching if re-added.

Public API: none. Wire: none.

## Closes

- [#11404](https://github.com/moq-dev/moq/issues/11404)
