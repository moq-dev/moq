# [M] Pass optional end timestamp when finishing standalone video tracks

## Goal

Allow standalone timed video publishers across `rs/moq-video`, `rs/moq-mux`, `rs/moq-ffi`, and active language wrappers (`py/`, `cpp/`, `c/`) to declare an explicit exclusive `end` timestamp on `finish(end)` (and `cut(end)` for frame-level importers) so finished standalone video tracks record a closed `[start, end)` catalog window and evict via catalog history (max age or 64-track cap) instead of remaining parked in a `Hold` until the broadcast closes.

Non-goals: synthesizing a final end from framerate (e.g., `last_pts + 1/fps`, which violates `AGENTS.md` and is wrong for VFR and screen capture); adding timestamps or synthetic ends to untimed `MoqMediaTrackStreamProducer` (`moq_mux::import::TrackStream`); changing the frozen `0.22` C ABI of `rs/libmoq` (see [/quest/parked/c-retire.md](/quest/parked/c-retire.md); C users get `end` through the generated `c/moq` package); or threading per-frame durations through raw `MoqFrame` or every `moq-video` encoder backend when `finish(end)` / `cut(end)` already provides one explicit end authority.

## Plan

Decided 2026-12-31 (maintainer, `/quest-import` triage of [#15049](https://github.com/moq-dev/moq/issues/15049)): ✅ plan a `[M]` breaking `0.23` quest updating `finish(end)` and `cut(end)` in place during the open `0.23` `phase = "breaking"` window before `0.23.0` cuts (avoiding additive `finish_at`/`cut_at` pairs in `0.23.x`), using explicit caller `end` authority only (fail closed by parking via `Hold` when omitted; never synthesize `last_pts + 1/fps`), and keeping untimed `MoqMediaTrackStreamProducer` explicitly parked until broadcast close.

Steps:

1. **Rust media cores (`rs/moq-mux`, `rs/moq-video`):**
   - **`moq_mux::container::Producer` (`rs/moq-mux/src/container/producer.rs:1402-1476,1806-1848`) & `moq_mux::catalog::Reach` (`rs/moq-mux/src/catalog/window.rs:176-237`):**
     - Leave `container::Producer::bound()` and `cut()` unchanged so existing non-terminal cut semantics (`end == newest` and cuts at source time below a moved keyframe, tested by `a_cut_below_a_written_frame_is_refused_for_every_kind` and `cut_at_the_source_end_below_a_moved_keyframe`) stay intact.
     - Add an explicit finish-time `end` path on `container::Producer` (or `finish_at` / `finish(end)` helper used by codec importers) applied **after** flushing buffered frames:
       - Reject an unscaled `end` on a timed track.
       - When frames were recorded in `self.reach`, validate `end` against the published reach that `Reach` recorded after keyframe placement (not `self.newest`, so moved keyframes use their published timestamp): return `InvalidEnd` if `end` is before `Reach`'s furthest recorded timestamp, or equal to it while `Reach` records only a frame start there (`ends == false`, i.e., no duration or prior cut has closed that point); accept `end == reach` when `ends == true` (e.g., `cut(Some(end))` followed by `finish(Some(end))`, or an Opus track whose packet duration already reached `end`). Enforce this whether or not a group is currently open (e.g., after a prior `cut(None)` or `discontinuity()`), so `finish(Some(end))` never succeeds while silently parking with `span.end == None`. Close any open group at `Some(end)` and record `self.reach.end(end)`.
       - When **no frames were published** (e.g., an unwatched `moq_video::encode::Producer` whose rendition was registered in the catalog at construction while writes were dropped) and the caller passes `Some(end)`, return no `Hold` (`Ok(None)`) and release the empty rendition's catalog entry and track name immediately instead of parking it until broadcast close.
   - **`moq_mux::import::Track` (`rs/moq-mux/src/import/track.rs:472-505`):**
     - `Track::cut(&mut self, end: Option<Timestamp>)` already accepts `end`. Update `Track::finish` in place to `pub fn finish(mut self, end: impl Into<Option<moq_net::Timestamp>>) -> Result<Option<crate::Hold>>` (matching `moq_mux::json::{Snapshot, Stream}::finish` in `rs/moq-mux/src/json.rs:236,336`), flushing any pending init picture from the codec splitter **before** validating/applying `end` and finalizing the track. On error, drop the track unfinished.
     - Keep `moq_mux::import::TrackStream` (`rs/moq-mux/src/import/track.rs:776-795`) unchanged: `TrackStream::decode(&mut self, data: &[u8])` accepts raw Annex-B/OBU byte streams with no caller timestamps, so its finish has no authoritative end and stays parked via `Hold`.
   - **`moq_video::encode::{Publisher, Producer}` (`rs/moq-video/src/encode/publisher.rs:213-220`, `rs/moq-video/src/encode/producer.rs:510-594`):**
     - Keep `moq_video::encode::Producer::cut(&mut self)` unchanged (it requests a keyframe from the encoder `Sink` for the next written frame rather than synchronously closing a `moq_mux` group).
     - Update `Publisher::finish(self, end: impl Into<Option<moq_net::Timestamp>>)` and `Producer::finish(self, end: impl Into<Option<moq_net::Timestamp>>)` in place to forward `end` to the underlying `moq_mux::codec::{h264,h265,av1}::Import` finish-with-end path.
     - **Critical flush-before-validate invariant:** `Producer::finish(end)` MUST drop `(ceiling, reservation)`, flush the encoder (`sink.flush().await?`), and drain/publish every remaining access unit (`while let Some(encoded) = sink.receive()? { publisher.publish(&encoded)?; }`), including buffered B-frames and lookahead pictures, **before** calling `publisher.finish(end)` so `end` is validated against the highest emitted picture timestamp recorded in `Reach`. Any drain or `end` validation failure drops `publisher` (and the track) unfinished rather than marking a truncated stream complete.
     - Update internal workspace callers (`rs/moq-video/src/encode/capture.rs`, `rs/moq-cli/src/publish/file.rs`, `rs/moq-gst/src/sink/pad.rs`, `rs/libmoq/src/video.rs:427`, `rs/libmoq/src/publish.rs:670`, and tests) to pass `None` where no authoritative end is known (or the known clip end where available). Per [/quest/parked/c-retire.md](/quest/parked/c-retire.md), `rs/libmoq` keeps its frozen `0.22` C ABI unchanged and only updates its internal Rust calls to keep building.

2. **FFI core (`rs/moq-ffi`):**
   - **`rs/moq-ffi/src/video.rs:1118-1135` (`MoqVideoProducer`):**
     - Update `MoqVideoProducer::finish(&self, end: Option<MoqTimestamp>) -> Result<(), MoqError>` in place (with `#[uniffi::method(default(end = None))]` where UniFFI codegen supports it cleanly across active and frozen targets). Reject an unscaled `end` as `MoqError::Invalid`, convert to `Option<moq_net::Timestamp>`, pass it to `lease.take().finish(end).await`, and park `owner.keep(hold)` only when `Some(hold)` is returned. Leave `MoqVideoProducer::cut(&self)` unchanged (encoder keyframe request).
   - **`rs/moq-ffi/src/media.rs:1498-1522` (`MoqMediaTrackProducer`):**
     - Update `MoqMediaTrackProducer::cut(&self, end: Option<MoqTimestamp>) -> Result<(), MoqError>` in place to validate/convert `end` (rejecting unscaled `end` as `MoqError::Invalid`) and pass it to `media.import.cut(end)` instead of hardcoding `None`. Route importer errors through `write_failed("cut", err)`, matching `finish`, so a rejected `InvalidEnd` maps to `MoqError::Invalid`.
     - Update `MoqMediaTrackProducer::finish(&self, end: Option<MoqTimestamp>) -> Result<(), MoqError>` in place to validate/convert `end`, pass it to `media.import.finish(end)`, and park `owner.keep(hold)` only when `Some(hold)` is returned.
     - Map `moq_mux::Error::InvalidEnd` in `MoqError::writing` (`rs/moq-ffi/src/error.rs:503`) to `MoqError::Invalid` (alongside `TimestampRewind`) so rejected `end` timestamps surface consistently across `MoqVideoProducer` and `MoqMediaTrackProducer`.
   - **`rs/moq-ffi/src/media.rs:1648-1662` (`MoqMediaTrackStreamProducer`):**
     - Keep `MoqMediaTrackStreamProducer::finish(&self)` parked until broadcast close (no `end` parameter) and update its doc comment to explain clearly why: `TrackStream` ingests raw untimed Annex-B/OBU byte streams with no caller timestamps, so no final end is known and none is synthesized.

3. **Active wrappers (`py/`, `cpp/`, `c/`) and frozen wrapper compile-compat (`go/`, `kt/`, `swift/`):**
   - **Python (`py/moq-rs/moq/video.py`, `py/moq-rs/moq/media.py`):**
     - Update `moq.video.Producer.finish(self, end: Timestamp | None = None) -> None`, `moq.media.TrackProducer.cut(self, end: Timestamp | None = None) -> None`, and `moq.media.TrackProducer.finish(self, end: Timestamp | None = None) -> None`.
     - Update `moq.media.TrackStreamProducer.finish` docstring to state clearly that raw untimed streams stay parked until broadcast close.
   - **C++ (`cpp/moq/`) & C (`c/moq/`):**
     - Regenerate the UniFFI C++ (`<moq/ffi/moq.hpp>`) and C (`<moq/ffi/moq.h>`) bindings and update `cpp/moq/test/probe.cpp` (and `cpp/moq/test/doc-samples.hpp` if touched) and `c/moq/test/probe.c` for the new signatures.
   - **Frozen wrappers (`go/wrapper/{video,media}/`, `swift/Sources/Moq/{Video,Media}.swift`, `kt/moq/`):**
     - Keep every frozen wrapper compiling cleanly against the updated UniFFI signatures per `AGENTS.md` (no new wrapper feature work required beyond compile compatibility).

4. **Tests, negative controls & verification:**
   - Add regression tests across Rust (`rs/moq-mux`, `rs/moq-video`, `rs/moq-ffi/src/test/retention.rs`), Python (`py/moq-rs/tests/test_local.py`), C++ (`cpp/moq/test/probe.cpp`), and C (`c/moq/test/probe.c`) verifying:
     1. Finishing standalone video (`MoqVideoProducer`, `MoqMediaTrackProducer::video`) with an explicit `end` (as well as `cut(Some(end))` followed by `finish(None)` or `finish(Some(end))` with the same `end` on `TrackProducer`, where the cut end is strictly past the last frame start and therefore a known exclusive end, and an Opus `TrackProducer` finished at its exact packet end) records a closed catalog `[start, end)` window, drops `Hold` (`parked() == 0`), and evicts via catalog history (max age cutoff and 64-track cap) releasing the track name and demand while active readers drain. Separately, a `cut(Some(end))` equal to the newest frame's start is valid for `cut`, but `finish(None)` stays parked and `finish(Some(end))` rejects.
     2. When `end = None` and neither a prior `cut(Some(end))` with an end strictly past the last frame start nor a frame duration established an end, finishing standalone video fails closed: leaves catalog `end == None`, does not synthesize `last_pts + 1/fps`, and keeps the track parked (`parked() == 1`) until broadcast close.
     3. Finishing an unwatched/empty `MoqVideoProducer` (where writes were dropped with no subscriber) with `Some(end)` returns no `Hold` (`parked() == 0`), removes the empty rendition from the catalog, and immediately releases its track name for reuse.
     4. **Negative controls:**
        - Encoder flush with delayed/buffered frames in `moq_video::encode::Producer::finish(Some(end))` validates `end` against the highest emitted picture timestamp after flushing and rejects an `end` at or below that timestamp (dropping the track unfinished rather than publishing a truncated track as complete).
        - Passing an `end` before `Reach`'s recorded reach, or equal to it while `Reach` records only a frame start (`ends == false`), in `finish(Some(end))` (both with an open group and after a prior `cut(None)` / `discontinuity()`), or an unscaled `end` on a timed track, fails loudly (`InvalidEnd` / `MoqError::Invalid`), while existing `container::Producer::cut` tests (`a_cut_below_a_written_frame_is_refused_for_every_kind`, `cut_at_the_source_end_below_a_moved_keyframe`) remain green.
        - Repeated `finish` or `write` after `finish` fails with `Closed`.
     5. Untimed `MoqMediaTrackStreamProducer::finish()` remains explicitly parked until broadcast close.
   - Mark the implementation PR title with `!` and document the breaking signature changes under `## Impact` (for `MIGRATE.md`).
   - Run `just check`, `just test interop --all`, and `just ci`.

Public API: breaking in 0.23 across `moq-video`, `moq-mux`, `moq-ffi`, `py/`, `cpp/`, and `c/` (`libmoq` stays on its frozen `0.22` C ABI per [/quest/parked/c-retire.md](/quest/parked/c-retire.md)). Wire: none.

## Closes

- [#15049](https://github.com/moq-dev/moq/issues/15049)

## Related

- [Pass optional end timestamp when finishing data tracks in moq-ffi and libmoq](/quest/0.23.x/ffi-finished-track-catalog-end.md) - sibling `#15018` quest for JSON data-track `end` timestamps
- [#15044](https://github.com/moq-dev/moq/pull/15044) - `feat(ffi)!: release finished media with catalog history`
- [Retire the hand-written libmoq crate](/quest/parked/c-retire.md) - freezes `libmoq` at `0.22` so C API additions land in generated `c/moq`
