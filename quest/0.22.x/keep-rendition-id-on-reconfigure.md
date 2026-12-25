# [M] Keep catalog rendition ID and move track on mid-recording decoder changes in Rust importers

## Goal

A decoder/identity change in a Rust importer (`Producer::reconfigure`) keeps its catalog rendition ID and points its existing `track` field at the new `<name>/<n>` track (with entry `version: 4`), so live and recorded HLS play continuously across the change under one URL, with `drafts/draft-lcurley-moq-hang.md` and `doc/setup/upgrade.md` updated in the same PR.

Boundaries:

- Activates the already-defined `moq-hang-04` `track != id` / entry `version: 4` behavior in Rust importers (matching JS `js/publish/src/publication.ts:152-172`), dropping `hang-03` reader compatibility for mid-stream decoder changes.
- No breaking Rust, JS, or FFI public API change (`just api-diff --deny` passes): `Producer::name()` and `Finished::name()` continue returning the catalog rendition ID while `Producer::demand().name()` and `(*producer).name()` return the underlying `<name>/<n>` MoQ track name.

## Plan

Decided (maintainer, triage of [moq-dev/moq#13815](https://github.com/moq-dev/moq/issues/13815)): ✅ allow Rust publishers to set `track !=` rendition ID now, updating the hang draft and upgrade guide together and dropping `hang-03` reader compatibility for mid-stream decoder changes (rejected: waiting for `0.23` / adding a breaking `replaces` field; closing).

### Background and verified readiness

- Today, a decoder identity change in `rs/moq-mux` renames the catalog key from `name` to `<name>/<n>` via `Rendition::fresh` (`rs/moq-mux/src/catalog/tracks.rs:671-686`), `catalog::Producer::fresh_track` (`rs/moq-mux/src/catalog/producer.rs:1373-1387`), `container::Producer::reconfigure` (`rs/moq-mux/src/container/producer.rs:680-725`), and `Guard::write` (`rs/moq-mux/src/catalog/producer.rs:1830`), which breaks HLS URL continuity under `/video/<id>/media.m3u8`.
- JS publishers already keep the catalog rendition ID and move `track` to `<id>/<n>` (`js/publish/src/publication.ts:152-172`).
- `rs/hang` already emits entry `"version": 4` automatically whenever `config.track(id) != id` via `renamed_version` (`rs/hang/src/catalog/reference.rs:41`, `rs/hang/src/catalog/audio/mod.rs:288`, `rs/hang/src/catalog/video/mod.rs:535`), and MSF conversion already resolves `config.track(id)` (`rs/moq-mux/src/catalog/producer.rs:2067`).
- Rust consumers already handle track moves under one rendition ID: `rs/moq-mux/src/container/fmp4/export.rs:1403`, `mkv/export.rs:157`, `flv/export.rs:1119`, `container/source.rs:447`, and recorded HLS (`rs/moq-hls/src/export/rendition/vod.rs` + `a_late_track_move_loses_nothing`).

### 1. Keep rendition ID and move `track` in `rs/moq-mux` (`catalog/tracks.rs`, `catalog/producer.rs`, `container/producer.rs`)

- **Allow identity changes when the resolved track changes (`check_identity` in `rs/moq-mux/src/catalog/tracks.rs:412`)**:
  - Compare `(previous.broadcast(), previous.track(name)) == (next.broadcast(), next.track(name))` for video, audio, text, and thumbnails: still return `Error::IdentityChanged` when a config changes identity fields in place on the **same** track, and allow the update when the entry moves to a **different** track.
- **Move `track` in place during `Producer::reconfigure` (`rs/moq-mux/src/container/producer.rs:680-725`, `rs/moq-mux/src/catalog/tracks.rs:671-765`, `rs/moq-mux/src/catalog/producer.rs:1373-1387,1830`)**:
  - Mint the successor MoQ track `<base>/<n>` via `catalog.fresh_track(&self.name, info)` (which keeps incrementing `revisions[base]` monotonically so a removed track name is never reused).
  - Set `config.track = Some(new_track.name().to_string())` on the successor `VideoConfig` / `AudioConfig` before publishing.
  - Keep ownership of the existing rendition ID (`self.name`) without acquiring a second catalog key or firing `Rendition::drop` on the outgoing `Producer` (which would otherwise delete the kept rendition ID from the catalog!). Update/transfer the existing `Rendition` atomically so a failed catalog write leaves the outgoing track and catalog entry untouched, then call `self.finish_in_place()?` to end the outgoing track cleanly and swap onto the new track/container while preserving `buffer_duration` and the measured group `interval`.
  - **Reset per-track jitter/delay floors on track move**: unlike an in-place update on the same track (`Rendition::set` at `tracks.rs:743-750`), moving to a new track starts a fresh jitter/delay floor (`self.measured = Estimate::default()` and skipping `Self::check_decrease`), preserving `reconfigure_keeps_floors_until_the_track_identity_changes` (`rs/moq-mux/src/container/producer.rs:2082-2142`).
  - Keep `catalog::Producer::sent(name)` / `stats()` (`catalog/producer.rs:1444-1465`) cumulative under the stable rendition ID.
  - Note interaction with [catalog-finished-tracks](/quest/0.23/catalog-finished-tracks.md): a decoder change moves the rendition entry to a new track rather than finishing the rendition entry.

### 2. Preserve `Producer::name()` semantics and audit callers (`moq-mux`, `moq-ffi`, `moq-gst`, `moq-video`, `ts/export.rs`)

- Keep `Producer::name()` (`rs/moq-mux/src/container/producer.rs:612`) and `Finished::name()` (`producer.rs:1745`) returning the **catalog rendition ID** (`rendition.name()`), while `Producer::demand().name()` and `(*producer).name()` (via `Deref<Target = moq_net::track::Producer>`) return the underlying `<name>/<n>` MoQ track name.
- Verify callers across crates:
  - `moq-ffi` (`rs/moq-ffi/src/test.rs:4329-4335`) and `moq-video` (`rs/moq-video/src/encode/producer/test.rs:752`, `capture.rs:1066`) already observe track rotation via `demand().name()` (`"hd/1"`, `"video/1"`).
  - `moq-gst` (`rs/moq-gst/src/sink/pad.rs:1003`) releases `self.names.end(track.name())`, so keeping `Producer::name()` as the catalog rendition ID keeps pad name tracking intact across reconfigures.
- Check `rs/moq-mux/src/container/ts/export.rs:3754`, which intentionally refuses a track move whose TS elementary-stream layout (`Kind`) changes after PAT/PMT was emitted (`ensure_supported!(!track.listed || same, ...)`), and update any TS export tests affected by Rust importers keeping the rendition ID on reconfigure.

### 3. Update draft, upgrade guide, and tests in the same PR

- **Draft (`drafts/draft-lcurley-moq-hang.md:132-133,148`)**: remove the temporary restriction telling publishers to keep `track` equal to the entry ID for `moq-hang-03` readers; state that publishers may keep the rendition ID and move `track` to a new track name (with entry `version: 4`) on decoder identity changes.
- **Upgrade guide (`doc/setup/upgrade.md:28`)**: update item 8 to note that Rust publishers now emit `track != id` with entry `version: 4` on mid-stream decoder changes, so catalog readers must be upgraded before publishers that reconfigure mid-stream.
- **Update existing rename assertions**:
  - `rs/moq-mux/tests/reconfigure.rs:39-43,67-71` (assert rendition ID stays `"video"` / `"audio"`, `config.track.as_deref() == Some("video/1")` / `Some("audio/1")`, serialized JSON carries `"version": 4`, `producer.demand().name()` is `"video/1"` / `"audio/1"`, and the previous track is finished).
  - `rs/moq-mux/src/container/producer.rs:2135-2142` (`reconfigure_keeps_floors_until_the_track_identity_changes`: rendition ID stays `name`, `demand().name()` rotates, fresh jitter/delay floors apply on the new track).
  - `rs/moq-mux/src/codec/h264/import.rs:560,593` (and any sibling codec/container importer tests asserting `import.name() == ".../1"`).
- **Add new tests**:
  - Repeated reconfigures (`"video"` -> `"video/1"` -> `"video/2"`) keep catalog ID `"video"`, increment track revision monotonically, and refuse in-place identity changes on `"video/1"` when `track` does not change.
  - End-to-end Rust importer -> live and recorded HLS test verifying playback stays continuous under one rendition URL across a mid-recording decoder (`avcC`/codec) change.
- Run `just ci`, `just rs hls-conformance`, `just api-diff --deny --changed=origin/main`, and `just test interop --all`.

Public API: none (behavior-only change; `Producer::name()` continues returning the catalog rendition ID and `demand().name()` returns the raw MoQ track name). Wire: activates existing `moq-hang-04` `track != id` / entry `version: 4` on Rust reconfigures (drops `hang-03` reader compatibility for mid-stream decoder changes).

## Closes

- [#13815](https://github.com/moq-dev/moq/issues/13815)

## Related

- [A finished track stays in the hang catalog with its start and end](/quest/0.23/catalog-finished-tracks.md) - a decoder change moves the entry to a new track rather than finishing it
- [Match FLV successor renditions using catalog metadata](/quest/0.24/flv-metadata-successor-matching.md) - other publishers can still rename renditions on reconfigure
