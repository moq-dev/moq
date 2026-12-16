# [M] Seek a broadcast by media timestamp in @moq/watch

## Goal

`Player` and `<moq-watch>` expose a `seek(timestamp)` method over a single broadcast (live cache or `archive::Consumer` recording) that resolves the catalog snapshot active at `timestamp`, resubscribes video, audio, and captions from the group containing `timestamp` (`Start::Time`), anchors `Sync` to the historical playhead without live catch-up skips under bounded decode buffering, and plays forward at real time without live-edge expiry.

Non-goals: switching between a live broadcast and a separate archive broadcast path, wall-clock seeking via `sync.clock`, and splicing back to the live edge (all remain in [DVR rewind](/quest/m4/archive-dvr.md)).

## Plan

Decided 2026-12-14 (maintainer, `/quest-import` of [#11773](https://github.com/moq-dev/moq/issues/11773)):

- ✅ Split single-broadcast `seek()` out of [DVR rewind](/quest/m4/archive-dvr.md) into `0.22.x`, self-containing historical `Sync` anchoring and bounded decode buffering here (since `#11955` was skipped) (rejected: promoting all of `archive-dvr.md` now).
- ✅ Take a media timestamp (`Duration` / PTS) first, deferring wall-clock seeking via `sync.clock` to [DVR rewind](/quest/m4/archive-dvr.md) (rejected: wall-clock only; typed union).
- ✅ Query the catalog track at `Start::Time` to resolve the rendition track names active at `timestamp` (rejected: using only the latest catalog, which breaks when a publisher kept one broadcast across ingest sessions minting new track names such as `0.avc3` -> `1.avc3`).

Guidance:

1. **API surface (`js/watch/src/player.ts`, `js/watch/src/element.ts`)**:
   - Add additive `seek(timestamp: Duration)` on `Player` and `<moq-watch>` (plus any minimal live-return / clear-seek affordance if needed to resume normal live-edge following on the same broadcast without breaking `just api-diff --deny js`).
   - Document boundary behavior clearly: playback starts at the group boundary containing `timestamp` (at or before `timestamp` inside a group, or after `timestamp` when `timestamp` falls in a gap between groups or before the oldest held group); `renderer.out.frame` / `sync.out.timestamp` reflect where playback actually started.
2. **Historical catalog lookup (`js/watch/src/broadcast.ts`)**:
   - When seeking to `timestamp`, subscribe/fetch the catalog track with `Start::Time(timestamp)` (using `@moq/net`'s time-range support) so `Broadcast` resolves the rendition track names and decoder configs in effect at `timestamp`, continuing forward through subsequent catalog updates as playback advances across ingest-session boundaries.
   - Handle `manual` catalogs and broadcasts whose catalog track holds no older snapshot cleanly (falling back to the earliest available catalog snapshot at or after `timestamp`).
3. **Media resubscription (`js/watch/src/video/decoder.ts`, `js/watch/src/audio/decoder.ts`, `js/watch/src/text/`)**:
   - Resubscribe video, audio, and caption tracks from `Start::Time(timestamp)` in oldest-first group order with live-edge expiry disabled (`maxAge` / live skip off behind the seek point) so historical groups are never dropped as stale relative to the live edge.
   - Reuse the `Start::Time` video subscription plumbing landed by [#11699](https://github.com/moq-dev/moq/pull/11699), extending it to audio and captions and clearing any stale retained frames/buffers from the previous playhead.
4. **Historical `Sync` anchoring and bounded decode buffering (`js/watch/src/sync.ts`)**:
   - Anchor `Sync` (`Clock`) cleanly to the seeked timeline so frames play forward at 1x real time from the seeked start without live catch-up skips (`fold` must not jump the reference forward to the live edge when historical groups arrive faster than real time).
   - Keep decode/read buffering bounded (backpressure on container/track consumption so reading an archive or deep cache faster than real time cannot accumulate unbounded decoded `VideoFrame`s or audio PCM buffers in memory).
   - Handle repeated `seek()` calls (superseding an in-flight seek cleanly), seeks while paused (decoding and painting the target frame without advancing until unpaused), and seeks into gaps or before the oldest held group.
5. **Tests**:
   - Add deterministic manual-clock unit tests in `js/watch/src/` (`player.test.ts`, `sync.test.ts`, `broadcast.test.ts`, `video/decoder.test.ts`, `audio/decoder.test.ts`) covering:
     - Seeking back inside a multi-group broadcast (audio + video + captions staying in sync at 1x without live catch-up skips or live-edge expiry).
     - Seeking across a catalog track-name change (`0.avc3` -> `1.avc3`), verifying the historical catalog at `Start::Time` selects the right track.
     - Seeking into a gap between groups and before the oldest held group.
     - Bounded memory/buffering when historical groups arrive faster than real time.
     - Repeated seeks and seeking while paused.
   - Update `js/watch/api/*.api.md` and run `just api-diff --deny js`.

Public API: additive `seek(timestamp: Duration)` on `Player` (`@moq/watch`) and `MoqWatch` (`@moq/watch/element`). Wire: none.

## Closes

- [#11773](https://github.com/moq-dev/moq/issues/11773)

## Related

- [DVR rewind](/quest/m4/archive-dvr.md) - builds archive-path switching, wall-clock `sync.clock` mapping, and return-to-live splice on top of this
- [Archive time ranges: late handlers, binding floors, and time ends](/quest/0.22.x/archive-time-followups.md) - complementary history-store time-range lookup follow-ups
