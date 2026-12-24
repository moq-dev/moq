# [L] Replay catalog history in unbounded fMP4, MP4, H.264, and H.265 exports

## Goal

An fMP4, MP4, H.264 or H.265 export without a max delay writes every track the catalog listed over time, each up to the point the catalog removed it.

Boundaries:

- Applies when `delay.max` is `None` (unbounded / from-start export, the CLI default since [moq-dev/moq#13631](https://github.com/moq-dev/moq/pull/13631)). Live exports with a bounded `delay.max` (and `ts`/`flv`/`mkv`) continue reading only the latest catalog and applying updates on arrival.
- Cutoff precision: audio cuts at the first frame at or past the catalog update's timestamp (`cutoff`), while video finishes any already-open GOP and cuts at the first keyframe at or past `cutoff` (or `GroupEnd` / track end) so B-frame reorder windows and reference dependencies are never severed mid-GOP. When an outgoing video track ends its group at or before `cutoff` (the normal swap boundary), the replacement starts with zero dropped groups; if an open GOP overruns `cutoff`, the replacement splices cleanly at its first keyframe past that GOP.
- Container semantics: `mp4::Export` (`late = true`) records late-joining tracks and incompatible codec changes (including same-name track moves) as additional tracks via `free` boxes. `fmp4::Export` (`late = false`) pre-declares every distinct track found in catalog history available up to EOF or the catalog's live edge before writing `moov`, continues compatible swaps and moves under the declared `track_id` via `settle_spares`, and still fails loudly with `TrackAdded` / `TrackChanged` only for brand-new or incompatible tracks arriving live after `moov` went out.
- No wire format changes.

## Plan

Decided 2026-12-24 (`/quest-import` of [moq-dev/moq#13633](https://github.com/moq-dev/moq/issues/13633)): ✅ read the catalog's full history when an export has no max delay and apply each timed update once media reaches its timestamp, reusing a shared catalog-history reader in `moq-mux` across `fmp4`, `mp4`, `h264`, and `h265` (rejected: draining only departing tracks to their removal point, which still misses mid-recording swaps; failing loudly when history lists unnameable tracks).

Decided 2026-12-24 (PR [moq-dev/moq#13648](https://github.com/moq-dev/moq/pull/13648) maintainer review):
- ✅ Add dedicated `history` constructors (`hang::catalog::Consumer::history`, `moq_mux::catalog::Consumer::history`, `catalog::Subscribing::history`, `catalog::Consumer::hang_history`, `Source::catalog_history`) plus defaulted `catalog::Stream::poll_caught_up(&mut self, waiter: &kio::Waiter) -> Poll<()>` (rejected: range-parameterized `with_range` / `catalog_range` constructors exposing `moq_net::track::Range`).
- ✅ Activate timed catalog application automatically when `delay.max == None` on `fmp4::Export`, `mp4::Export`, `h264::Export`, and `h265::Export` (rejected: requiring explicit opt-in via a `Stream` capability flag or exporter builder method).
- ✅ Finish already-open video GOPs at removal or swap cutoff, cutting at the first keyframe at or past `cutoff` (or `GroupEnd`/end) (rejected: cutting strictly at the last picture before `cutoff`).

### 1. Media-timestamped catalog updates in importers (`rs/moq-mux/src/catalog/`, `rs/moq-mux/src/container/`)

Today `Rendition::set` (`rs/moq-mux/src/catalog/tracks.rs:752`) and `Rendition::drop` (`rs/moq-mux/src/catalog/tracks.rs:918`) publish through `self.catalog.edit()`, which leaves `stamp: Stamp::Unstamped` (`rs/moq-mux/src/catalog/producer.rs:1062`), so `Outputs::emit` stamps updates with wall-rate `clock.now()`. When a file is piped into `moq import` faster than real time (without `-re`), a mid-file swap or removal at media time 300 s is stamped near 1 s, which would cut the outgoing track minutes early:

- Add media-timestamped publish support on `Rendition` (e.g. `set_at(config, at)` and recording the producer's latest written media timestamp so drop/removal stamps at that media time), clamping monotonically via `crate::start::next` so concurrent edits at the same media timestamp still get strictly ascending catalog group keys.
- Wire `fmp4`, `flv`, `mkv`, and `ts` importers (`rs/moq-mux/src/container/{fmp4,flv,mkv,ts}/import.rs`) to stamp rendition additions, codec-change swaps, and removals with the media timestamp where the change occurs.

### 2. Catalog history subscription (`rs/hang`, `rs/moq-mux`)

Today `moq_mux::Source::catalog` (`rs/moq-mux/src/source.rs:308`), `catalog::Consumer::new` / `Subscribing::new` (`rs/moq-mux/src/catalog/consumer.rs:82`), and `catalog::Consumer::hang` subscribe latest-only: `hang::catalog::Consumer::new(track, Duration::ZERO)` (`rs/hang/src/catalog/consumer.rs:60`, `rs/moq-mux/src/catalog/hang/consumer.rs:26`) sends `Start::Live { min: 0, max: 0 }` with `holds: false`, and `msf::Consumer` (`rs/moq-mux/src/catalog/msf/consumer.rs:48-58`) subscribes with `None` (`Start::LATEST`) and drains pending groups to the newest. Because `fmp4::Export`, `mp4::Export`, `h264::Export`, and `h265::Export` take an already-subscribed `S: catalog::Stream` (often wrapped in `Select` or `moq-cli`'s `ExportCatalog`), add dedicated `history` constructors across `hang` and `moq-mux`:

- **`rs/hang/src/catalog/consumer.rs`**: add `Consumer::history(track)` subscribing with `Range::ALL` (`Start::Oldest`, `Order::Ascending`, `PRIORITY.catalog`) and `holds: true` so `poll_snapshot` yields every group in order with its `at: Timestamp`, plus `poll_caught_up(&mut self, waiter: &kio::Waiter) -> Poll<()>`. Because `Ordered::poll_largest` (`rs/moq-net/src/model/track/ordered.rs:626`) is a change-stream that returns `Poll::Pending` when unchanged, cache its latest reported `largest` position and `ended` flag inside `Consumer`, and advance the consumer's consumed group cursor across skipped malformed/failed groups and `Ordered` gaps so `poll_caught_up` resolves cleanly once the cursor reaches `largest` (or the track ends) and never stalls.
- **`rs/moq-mux/src/catalog/msf/consumer.rs`**: add `holds: bool` mirroring `hang::catalog::Consumer` so history mode subscribes with `Range::ALL` (`Order::Ascending`, `PRIORITY.catalog`), yields one group per `poll_next`, and exposes `poll_caught_up(&mut self, waiter: &kio::Waiter) -> Poll<()>` using the same cached `largest`/`ended` state from `Ordered::poll_largest` and advancing the consumed cursor across skipped/failed groups and `Ordered` gaps.
- **`rs/moq-mux/src/catalog/{hang/consumer,consumer,stream,select}.rs`, `rs/moq-mux/src/source.rs`**: expose `hang::Consumer::history`, `catalog::Consumer::history(&broadcast, format)`, `catalog::Subscribing::history(&broadcast, format)`, `catalog::Consumer::hang_history(track)`, and `Source::catalog_history(format)` for both Hang and MSF catalogs, plus a defaulted `Stream::poll_caught_up(&mut self, waiter: &kio::Waiter) -> Poll<()>` (default `Poll::Ready(())`, implemented by `catalog::Consumer` and forwarded by `Select`, `Box<S>`, and `moq-cli`'s `ExportCatalog`) so `fmp4::Export` can wait for async/archived catalog history up to `largest` / EOF before emitting `moov`.
- **Cross-package sync (`js/hang`)**: `js/hang`'s `WatchConfig` / `watch` (`js/hang/src/catalog/root.ts:454`) has no JS exporter counterpart and wraps `js/json`'s `Snapshot.Consumer` (which currently only accepts `delay?: Duration` for live joins), so `js/hang` stays unchanged in this quest rather than adding an unused `history?: boolean` option.

### 3. Shared timed catalog-history reader (`rs/moq-mux/src/catalog/`)

Add an internal (`pub(crate)`) catalog-schedule helper shared by `fmp4::Export` (which also backs `mp4::Export`) and `annexb::Export` (which backs `h264::Export` and `h265::Export`):

- **Arrival mode (`delay.max.is_some()`)**: drains ready snapshots on arrival, matching current behavior.
- **Timed history mode (`delay.max.is_none()`)**:
  - Applies the **first** snapshot immediately (no media tracks exist yet) and applies any snapshot with an unscaled `at` (`at.scale().is_none()`, per `rs/moq-mux/src/catalog/stream.rs:31`) immediately on arrival.
  - Holds **at most one** lookahead snapshot (`pending: Option<Timed<Catalog<E>>>`, O(1) memory) after init (during `fmp4::Export`'s pre-init scan, see Section 5 below, transitions are coalesced and bounded by `MAX_RENDITIONS`).
  - **Gate all active `Reading` tracks at `cutoff = time(pending.at)`** so no track races past `S1.at` into a subsequent `S2`'s interval before `S1` is applied and `S2` is peeked:
    - Audio: when a frame arrives with `time(frame.timestamp) >= cutoff`, stash that single event (1 slot per track) and stop polling that track's source until `pending` applies.
    - Video: stash on a keyframe with `time(frame.timestamp) >= cutoff`, finishing any open GOP cleanly. For `Event::FrameEnd { end, opens }` when `time(end) >= cutoff` (and no open reorder lookahead holds earlier pictures): apply `Event::FrameEnd { end, opens: false }` first to stamp the outgoing group's final frame duration before marking the track gated at the GOP boundary (never stashing and discarding it on removal), whereas `Event::FrameEnd { end, opens: true }` gates directly.
  - **Exporter-supplied affected check**:
    - For multi-track `fmp4::Export` / `mp4::Export`, a `Reading` track is affected when `pending` removes, disables, moves, or changes its catalog entry.
    - For single-rendition `annexb::Export`, the active track is affected whenever `pending` would pick a **different rendition** (different name, target track/broadcast, `Convert` config, or `None`), including when a higher-ranked rendition is added while the current one remains listed.
  - **Trigger `pending`** without deadlocking live disabled tracks:
    - Expose `caught_up(&mut self, waiter) -> bool` on `ExportSource`, caching `largest`/`ended` from `Ordered::poll_largest` (since it is a change-stream) and advancing its consumed cursor across `Ordered` gaps and skipped groups (true once the track's live feed reported `largest` and every group up to `largest` has been delivered, with `poll_event` pending; false while archived/in-flight groups below `largest` remain unread).
    - Apply `pending` once every affected `Reading` track has either (a) reached `cutoff` (stashed an event at `>= cutoff`), (b) ended (`Phase::Ended`) or failed (`Phase::Lost`), or (c) is being removed/disabled/replaced by `pending`, has caught up to its reported `largest` group (idle live track such as `js/publish` setting `enabled: false` without ending the track at `js/publish/src/audio/encoder.ts:106-109`), and every unaffected `Reading` track is already gated at `cutoff` (or none exist). Also apply immediately when no `Reading` tracks exist.
    - Leaving unaffected tracks out of the trigger avoids stalling a live unbounded export on a sparse/static track (such as a screen share) while still preventing it from racing past `cutoff`, and checking `caught_up` prevents cutting off in-flight archive fetches.
  - **On apply**: removed/disabled/moved tracks drop their stashed `>= cutoff` event; kept tracks (e.g. bitrate-only updates) replay their stashed event on the next poll with zero frame loss.

### 4. History-mode track continuation (`rs/moq-mux/src/container/source.rs`)

Fix `ExportSource::resuming` / `continuing` (`rs/moq-mux/src/container/source.rs:473-502`) and `spliced` (`rs/moq-mux/src/container/source.rs:736-757`) when `self.delay.max.is_none()`:

- Moving or continuing onto a different target track (`resume.target != self.target`) currently sets `self.start().join = Join::Live` (`Start::LATEST`), jumping to the last group of a recorded replacement track and dropping everything between the swap and EOF. When `self.delay.max.is_none()`, keep `Join::Delay` (`Range::ALL`, `Order::Ascending`) instead.
- On `SUBSCRIBE_OK`, when `self.delay.max.is_none()`, `self.splice` is set, and `track.info().timescale` is scaled, update the subscription start to `Start::Time` at `splice.read` (in the target track's timescale) so a pre-existing archived track skips pre-swap objects instead of downloading from time 0.
- In `spliced()`, when `self.delay.max.is_none()`, skip pre-splice groups (`at <= splice.read`) without failing `RenditionRewound` on a second overlapping group (non-monotonic timestamps within a track are still caught by `Consumer`). Keep the strict single-group check for bounded live joins (`delay.max.is_some()`).
- When rejoining the **same** track after a timed departure/disable (`resume.target == self.target`) at a later snapshot `at` with `delay.max.is_none()`, advance the floor with `Start::Time(at)` alongside `resume.cursor` (and drop `< at` in `spliced`) so media produced while the track was unlisted/disabled is not replayed. Apply the same `Start::Time(at)` floor (and `spliced` drop `< at`) to any track newly added by a non-initial timed snapshot (including when `pending` applies immediately because no existing track is affected), so pre-existing unlisted or sibling tracks do not replay media produced before `at`.

### 5. Exporter integration

- **`fmp4::Export` (`rs/moq-mux/src/container/fmp4/export.rs`)**:
  - Replace the eager drain loop (`export.rs:1045-1054`) with the shared timed catalog reader.
  - **Pre-init history scan (`!self.late && self.delay.max.is_none()`)**: while `Init::Waiting`, drain catalog history until EOF or `Stream::poll_caught_up` reports `Poll::Ready(())` (coalescing metadata-only snapshots that do not change the track set or sample entries, and bounding buffered transitions and distinct declared tracks by `MAX_RENDITIONS`, 256). Declare every distinct track added in that history (such as audio turned on after video started, or an incompatible codec swap) in the initial `moov` so existing recordings that succeed today never regress to `TrackAdded`, while still replaying the timed schedule so each track writes only during its listed intervals (compatible same-medium swaps continue under the declared `track_id` via `settle_spares`). Once `moov` is written, any genuinely new or incompatible track arriving live later still fails with `TrackAdded` / `TrackChanged`.
  - Clear a track's stashed event inside `depart` (`export.rs:699`) and on track move (`export.rs:1405`), and keep it across in-place `reconfigure`.
- **`mp4::Export` (`rs/moq-mux/src/container/mp4.rs`, `rs/moq-mux/src/container/fmp4/export.rs`)**:
  - While `Init::Waiting` with non-empty `self.tracks` (`self.late == true`), keep `init` anchored to the first non-empty snapshot so late-joining tracks use the existing `free`-box late-track path.
  - Handle **incompatible same-name track moves** (`self.late == true`): when a rendition keeps its catalog ID but moves to a new track with a different codec or sample entry (as `js/publish/src/publication.ts:164-209` does via `<id>/<n>`), `rejoin` -> `describe` (`export.rs:760-764`) currently fails with `TrackChanged`. When `self.late == true`, retire the old track (retaining its declaration in `declarations()` for `mp4::Export::finish`'s final `moov`) and open a fresh `Fmp4Track` with a new `track_id` instead of failing.
- **`h264::Export` and `h265::Export` (`rs/moq-mux/src/codec/annexb/export.rs`, `h264/export.rs`, `h265/export.rs`)**:
  - Replace the eager drain loop (`annexb/export.rs:67-76`) with the same shared timed catalog reader, marking the current track affected whenever the pending snapshot picks a different rendition (including a newly added higher-ranked rendition).
  - Stash the first keyframe `>= cutoff` **before** updating `self.playhead` so a replacement track starting at `cutoff` is strictly `> self.playhead` and its first keyframe is not skipped by `joining`.
  - When `track.source.poll_read` returns `Ok(None)` (track finished) or `Err` with `track.source.lost()` while a held snapshot is pending, apply the pending snapshot and continue looping instead of parking (`Poll::Pending`) or failing prematurely; propagate the loss error only if no catalog update replaces or removes the lost track.
  - Fix the stale doc comment in `h264/export.rs:28` and `h265/export.rs:26` ("best ranked" instead of "first by BTreeMap order").
- **`moq-cli` and docs (`rs/moq-cli/src/subscribe.rs`, `doc/bin/cli.md`)**:
  - In `Subscribe::stream` (`rs/moq-cli/src/subscribe.rs:627`), open the history catalog stream for `Fmp4`, `Mp4`, `H264`, and `H265` when `self.args.max_delay.is_none()`, keeping `source.catalog` when `max_delay.is_some()` and for `Mkv`, `Flv`, `Ts`.
  - Update `doc/bin/cli.md:241` to remove the latest-catalog-only caveat added in [moq-dev/moq#13631](https://github.com/moq-dev/moq/pull/13631).

### 6. Verification

- **Fast-import timestamping tests**: piping a multi-config/track-change file faster than real time into `fmp4`/`flv`/`mkv`/`ts` importers stamps the catalog update at the media PTS rather than wall `clock.now()`, and unbounded export writes the full pre-change and post-change media.
- **Catalog history unit tests**: Hang and MSF `catalog::Consumer` history mode yields every snapshot in order with timestamps and reports `poll_caught_up` accurately on finished and live tracks (while latest-only constructors remain unchanged), including recovering cleanly without stalling when the `largest` catalog group is malformed or skipped.
- **fMP4 and MP4 export tests (`rs/moq-mux/src/container/fmp4/export_test.rs`, `rs/moq-mux/src/container/mp4.rs`)**:
  - Track removed mid-recording writes audio up to the exact removal timestamp and video through its open GOP up to the first keyframe at or past removal (even when underlying tracks hold later frames), preserves the outgoing group's final sample duration when `Event::FrameEnd { end, opens: false }` lands at or past `cutoff` before removal, and continues remaining tracks to EOF.
  - Mid-recording same-codec swap (both same-name track move and new-name `video_1` -> `video_2`) writes all pre-swap and post-swap media with ascending timestamps and zero dropped replacement groups when the outgoing GOP ends at or before `cutoff`, and splices cleanly past an overrunning open GOP when removed mid-GOP.
  - Recording whose first snapshot lists only video and a later snapshot adds audio succeeds in `fmp4::Export` (both tracks declared in `moov` and written) and `mp4::Export`, while a live addition after `moov` still fails `TrackAdded` in `fmp4::Export`.
  - Non-initial timed snapshot adding a pre-existing track at `at` (including when no existing track is affected) starts at `Start::Time(at)` and drops pre-`at` media without replaying frames produced before `at`.
  - MP4 recording with a same-name rendition moving to a track with a different codec (`<id>/<n>` pattern) retires the old track and writes a second track in the final `moov` instead of failing `TrackChanged`.
  - Chained multi-snapshot sequence (`S0 -> S1 -> S2`, where `S1` removes audio and `S2` swaps video) does not let video race past `S1.at` into `S2`.
  - Track disabled and later re-enabled skips the disabled interval and resumes cleanly.
  - Live unbounded export where a track is disabled (`enabled: false`) and left open and idle (mirroring `js/publish`) advances immediately once unaffected tracks reach `cutoff` without freezing, and a sparse/static unaffected track does not stall updates to another track.
  - Scale-less catalog tracks and bounded `delay.max = Some(...)` exports keep arrival-order semantics.
- **H.264 and H.265 export tests (`rs/moq-mux/src/codec/annexb/export/test.rs`, `h264/export.rs`, `h265/export.rs`)**:
  - Unbounded recording with mid-recording removal (with trailing frames past removal), same-name track move with new SPS/PPS/VPS, new-name rendition swap, addition of a higher-ranked rendition (`720p` at t=0, `1080p` added at t=10 writing 0..10 s from `720p` before switching), live disable without closing the track, disable/re-enable, and track loss followed by a replacement snapshot.
- **CLI integration test (`rs/moq-cli/src/subscribe/test.rs`)**:
  - End-to-end `moq export fmp4`, `mp4`, `h264`, and `h265` (default `--max-delay` unset) over a finished broadcast whose catalog adds, swaps, and removes tracks mid-recording writes all tracks up to removal, while `--max-delay 500ms` keeps live-join behavior.
- Confirm additive-only public API via `just api-diff --deny`.

Public API: additive `history` constructors (`hang::catalog::Consumer::history`, `moq_mux::catalog::Consumer::history`, `catalog::Subscribing::history`, `catalog::Consumer::hang_history`, `Source::catalog_history`) plus defaulted `catalog::Stream::poll_caught_up(&mut self, waiter: &kio::Waiter) -> Poll<()>`. Wire: none.

## Closes

- [#13633](https://github.com/moq-dev/moq/issues/13633)

## Related

- [VOD and range HLS playlists over an archive in moq-hls](/quest/0.22.x/hls-archive-vod.md) - also reads archived catalog history (currently claimed by draft PR [moq-dev/moq#13609](https://github.com/moq-dev/moq/pull/13609))
- [Share one export reader across FLV, MKV, and fMP4](/quest/0.24/mux-shared-export-reader.md) - later consolidation of fMP4 onto a shared export reader
- [moq-dev/moq#13631](https://github.com/moq-dev/moq/pull/13631) - made unbounded export read from the start and documented the latest-only catalog gap
