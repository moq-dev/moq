# [S] Preserve catalog entries on clean shutdown in RTSP ingest and libmoq

## Goal

In-tree publishers that end cleanly finish the catalog while every finished rendition is still listed, with no breaking API or wire change; renditions removed mid-broadcast still disappear for live viewers.

Boundaries:

- Plain `Rendition::drop` stays the remove path (`rs/moq-mux/src/catalog/tracks.rs:913-927`, `rs/moq-mux/src/catalog/producer.rs:1952-1961`); `Finished` keeps the catalog entry until dropped (`rs/moq-mux/src/container/producer.rs:1724-1738`).
- No wire or catalog schema change (wire-level finished-track windows stay in [catalog-finished-tracks](/quest/0.23/catalog-finished-tracks.md)).
- No breaking public API change while `version.json` `phase = "additive"` (`just api-diff --deny` passes).

## Plan

Decided (maintainer, [moq-dev/moq#13812](https://github.com/moq-dev/moq/issues/13812)):
- ✅ Fix clean shutdown order in both RTSP ingest and `libmoq` (changing `libmoq` to keep caller-authored catalog entries listed on clean close, while mid-broadcast drops still remove entries) (rejected: RTSP only keeping `libmoq` removal; folding into wire-gated [catalog-finished-tracks](/quest/0.23/catalog-finished-tracks.md); closing). Reject the issue's suggestion of keeping entries on plain drop, which conflicts with the settled rule in [catalog-finished-tracks](/quest/0.23/catalog-finished-tracks.md).
- ✅ Add additive `moq_rtsp::Finished` and `Client::pull_finished(...) -> Result<(End, Finished)>` in `0.22.0` so both `libmoq` and `moq import rtsp` preserve finished track handles across `catalog.finish()` without breaking `Client::pull` (rejected: fixing `libmoq` now and deferring changing `Client::pull` directly to `Result<(End, Finished)>` in `0.23`).

### 1. Fix `libmoq` clean close order (`rs/libmoq/src/publish.rs`)

Two ordering bugs currently empty the catalog before `broadcast.catalog.finish()`:

- `Children::close()` (`rs/libmoq/src/publish.rs:179-185`) replaces `Family::Open { open, kept }` with `Family::Closed` and immediately drops `kept` (every `Finished` media, container, and encoder handle!) inside `State::publish_close()` (`publish.rs:1732`) before `Closing::run` ever calls `Publish::close()`.
- `Publish::close()` (`rs/libmoq/src/publish.rs:453-477`) explicitly removes caller-authored `broadcast.video` and `broadcast.audio` entries and commits before calling `broadcast.producer.close()`, `release()`, and finally `broadcast.catalog.finish()`.

Fix:

- Return `(HashSet<Child>, Vec<Box<dyn Send>>)` from `Children::close()` and carry `kept` on `Closing` alongside the open child releasors.
- In `Publish::close()` (when `!broadcast.ended`):
  1. Remove the block that deletes caller-authored `broadcast.video` / `broadcast.audio` entries on clean close (mid-broadcast `video_remove`, `audio_remove`, `media_free`, and `container_free` still remove entries immediately for live viewers).
  2. Call `broadcast.producer.close()` first so any still-open (unfinished) tracks end as `Unroutable` rather than looking like a renewal (`closing_a_broadcast_ends_its_open_tracks` at `publish.rs:1808`).
  3. Run `release()` to drop only **unfinished** open child handles (removing unfinished renditions from the catalog as today).
  4. Call `broadcast.catalog.finish()` while every finished track in `kept` and every caller-authored entry in `broadcast.video` / `broadcast.audio` is still listed.
  5. Drop `kept` after `broadcast.catalog.finish()` (`Rendition::drop` calls `self.catalog.edit()`, which sees the finished catalog and is a no-op), then run `broadcast.driver.check()`.
- Leave mid-broadcast `json_snapshot_finish` / `json_stream_finish` removal behavior unchanged (`json_tracks_are_advertised_in_the_catalog` in `rs/libmoq/src/test.rs`).
- Update `a_failed_catalog_retire_still_ends_children_unroutable` (`publish.rs:1829-1867`), which previously relied on caller-authored retirement during `Publish::close`, so it still verifies that a failed close ends open children as `Unroutable`.

### 2. Fix RTSP ingest clean shutdown order (`rs/moq-rtsp/src/lib.rs`, `rs/moq-rtsp/src/client.rs`, `rs/moq-cli/src/rtsp.rs`)

- `Track::finish` (`rs/moq-rtsp/src/client.rs:534-542`) currently calls `import.finish().map(drop)`, and `Ingest::finish` (`client.rs:1363-1369`) discards `Finished` inside both `Client::pull` (`client.rs:283`) and `Drop for Ingest` (`client.rs:949-954`) before `rs/moq-cli/src/rtsp.rs:124` calls `catalog.finish()`.
- Add additive `moq_rtsp::Finished` and `Client::pull_finished` without changing `Client::pull` so `just api-diff --deny` passes under `phase = "additive"`:
  - Add opaque `pub struct Finished` (re-exported from `rs/moq-rtsp/src/lib.rs`) holding the finished `h264`/`h265`/`aac` handles (mirroring `moq_mux::container::Finished`), keeping their catalog entries alive until dropped.
  - Return `moq_mux::Result<FinishedTrack>` from `Track::finish` and `Result<Finished>` from `Ingest::finish`.
  - Add `Client::pull_finished(&self, broadcast, catalog) -> Result<(End, Finished)>` in `rs/moq-rtsp/src/client.rs`, and keep `Client::pull(&self, broadcast, catalog) -> Result<End>` delegating to `pull_finished` and dropping `Finished`.
  - Shared-catalog multi-pull restarts (`two_sessions_restart_together_on_a_jump` in `rs/moq-rtsp/src/client/test.rs:363-367`): because two pulls can share one `catalog`, `Client::pull_finished` never calls `catalog.finish()` itself (a second call would return `Err(Closed)`). Instead, callers pin each `pull_finished` future across `tokio::select!`, hold the winning pull's `Finished` handle **and** the unfinished sibling pull future alive across `catalog.finish()`, and then drop both (so the sibling's `Drop for Ingest` finishes its tracks after the catalog is already finished, keeping every rendition listed).
- Update `rs/moq-cli/src/rtsp.rs:114-129` to call `client.pull_finished(...)` and **pin the pull future** across `tokio::select!`:
  - On `Ok((end, _finished))`: hold `_finished` across `catalog.finish()` and `route.broadcast().close()`, then drop `_finished`.
  - On `target.ingest.stop.stopped()`: call `catalog.finish()` **before** dropping the pinned pull future so `Drop for Ingest` finishes the tracks cleanly after the catalog is already finished (avoiding removal updates), then drop the pull future and close the broadcast.
  - On `Err(_)`: drop `catalog` without finishing it, then drop the pull future and close the broadcast as today.
- Update `rs/moq-rtsp/README.md` (and crate docs in `rs/moq-rtsp/src/lib.rs`) to show `pull_finished` holding `_finished` across `catalog.finish()`.

### 3. Verify sibling in-tree publishers

- RTMP (`rs/moq-rtmp/src/server.rs:1959-1985`, `rs/moq-rtmp/src/dial.rs:796-806`), SRT/TS republish (`rs/moq-srt/src/ts.rs:233-238`), and FFI track finishes already retain `Finished` handles across `catalog.finish()`.
- Quickly verify GStreamer sink shutdown order (`rs/moq-gst/src/sink/imp.rs:764-806, 1214-1261` and `rs/moq-gst/src/sink/pad.rs:985-1035`) keeps every `Closed` handle across `catalog.finish()` on both EOS and stop, fixing if any path drops early.

### 4. Verification

- Add regression tests in `rs/libmoq/src/publish.rs` / `rs/libmoq/src/test.rs`:
  - Finished media/container tracks and caller-authored video/audio entries remain listed in the final finished catalog after `publish_close`.
  - Mid-broadcast `video_remove`, `audio_remove`, `media_free`, and unfinished open tracks on `publish_close` still disappear from the catalog, and open tracks still end as `Unroutable`.
- Add regression tests in `rs/moq-rtsp/src/client/test.rs` and `rs/moq-cli/src/rtsp/test.rs`:
  - Clean RTSP end (`End::Closed`, `End::Jumped`, shared-catalog multi-pull restart as in `two_sessions_restart_together_on_a_jump`, and `stop.stopped()`) finishes the catalog with all published video and audio renditions still listed.
- Run `just ci` and `just api-diff --deny --changed=origin/main`.

Public API: additive `moq_rtsp::Finished` and `Client::pull_finished` (none for `libmoq`). Wire: none.

## Closes

- [#13812](https://github.com/moq-dev/moq/issues/13812)

## Related

- [A finished track stays in the hang catalog with its start and end](/quest/0.23/catalog-finished-tracks.md) - wire-level finished-track windows in `0.23`; plain drop stays the remove path
