# [S] Expose opt-in track inventory loss and resync on Tracks

## Goal

External Rust readers can opt in at track-listing cursor creation to see `TracksEvent::Incomplete` and repeated `TracksEvent::Synced` from `Tracks::poll_next` (with no duplicate `next` / `next_update` methods), verified by cross-crate two-hop recovery tests (including recovery with unchanged names) and mirrored in `@moq/net`.

## Plan

Imported 2026-12-20 from [#12724](https://github.com/moq-dev/moq/issues/12724) (regression from [#12153](https://github.com/moq-dev/moq/issues/12153) after [moq-dev/moq#12566](https://github.com/moq-dev/moq/pull/12566) made `Tracks::poll_next_update` and `TracksUpdate::Incomplete` private).

Per the 2026-12-18 maintainer decision recorded with [#12566](https://github.com/moq-dev/moq/pull/12566): do not expose duplicate `next` / `next_update` methods. Instead, let callers opt in at cursor creation so a single `Tracks::poll_next` / `Tracks.next()` stream delivers `TracksEvent::Incomplete` and repeated `TracksEvent::Synced` while plain `Consumer::tracks()` keeps suppressing them by default.

Steps:
- In `rs/moq-net/src/model/listing.rs`, add `TracksEvent::Incomplete` (additive on `#[non_exhaustive] pub enum TracksEvent`) and an additive opt-in cursor constructor/options on `broadcast::Consumer` (e.g., `tracks_with` / `TracksOptions`) so opted-in `Tracks` readers receive `Incomplete` and subsequent `Synced` through `Tracks::poll_next`, removing the separate `TracksUpdate` split where no longer needed.
- Mirror the opt-in cursor creation in `js/net/src/listing.ts` and `js/net/src/broadcast.ts` without breaking published TypeScript consumers: keep `Broadcast.Tracks` and the closed 4-member `Broadcast.TracksEvent` union unchanged in `0.22.x` (so existing exhaustive switches keep compiling), and expose an additive opt-in cursor constructor/overload on `Broadcast.Consumer` (e.g., `tracks({ resync: true })`) returning a dedicated single-`next()` / `[Symbol.asyncIterator]()` cursor yielding `Broadcast.TracksUpdate` (`Broadcast.TracksEvent | { kind: "incomplete" }`), with no duplicate `next` / `nextUpdate` methods on one cursor and staying cleanly additive under `just api-diff --deny`.
- Add cross-crate two-hop recovery tests in Rust (covering both added tracks and recovery when no track names change across `Incomplete` -> `Synced`, mirroring `parked_listing_recovers_across_two_hops`) and matching `@moq/net` tests.

Public API: additive opt-in track-listing cursor creation and `TracksEvent::Incomplete` / repeated `Synced` in `moq-net`, plus an additive opt-in `Broadcast.TracksUpdate` cursor in `@moq/net` keeping `Broadcast.TracksEvent` closed. Wire: none.

## Closes

- [#12724](https://github.com/moq-dev/moq/issues/12724)
