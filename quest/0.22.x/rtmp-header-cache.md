# [S] Add bounded per-track HeaderCache and Message helpers to moq-rtmp

## Goal

`rs/moq-rtmp` exposes a bounded per-track `HeaderCache` plus `Message::is_video_keyframe()` and `Message::is_sequence_header()` with private FLV parsing internals, keyed by track ID and accurate for every track in multitrack E-RTMP packets, so `moq-dev/obs`'s `moq-ingest` can delete its local `cache.rs`. Non-goals: exposing `moq-mux`'s private FLV constants publicly, blocking on `kodecs-flv`, or changing wire behavior.

## Plan

Decided 2026-12-24 (maintainer, `/quest-import` of [moq-dev/moq#13829](https://github.com/moq-dev/moq/issues/13829)):

- ✅ Add bounded per-track `HeaderCache` plus `Message::is_video_keyframe()` and `Message::is_sequence_header()` as public API on `moq-rtmp` now with private FLV parsing internals (later backed by `kodecs-flv` if adopted), fixing the multitrack and codec-switch ordering bugs from `moq-ingest`'s local cache rather than porting it verbatim (rejected: blocking on `kodecs-flv`, exposing `moq-mux` FLV constants, or keeping the cache in `moq-dev/obs`).

### 1. Public API (`rs/moq-rtmp/src/dial.rs`, `rs/moq-rtmp/src/lib.rs`, private `flv.rs` / `cache.rs`)

- **`Message` helpers (`rs/moq-rtmp/src/dial.rs:616`)**:
  - Add `pub fn is_video_keyframe(&self) -> bool` and `pub fn is_sequence_header(&self) -> bool` on `Message` (with one plain doc line each; `#![warn(missing_docs)]` is enabled in `rs/moq-rtmp/src/lib.rs`).
  - Handle legacy FLV video (AVC `CodecID == 7`: `FrameType == 1` keyframe, `AVCPacketType == 0` sequence header vs `AVCPacketType == 1` coded NALU so a legacy AVC sequence header is classified as a sequence header, not a coded video keyframe) and legacy AAC audio (`SoundFormat == 10`, `AACPacketType == 0`), plus Enhanced RTMP video (`first & 0x80 != 0`, keyframe `(first >> 4) & 0x07 == 1`, `SequenceStart == 0`, `CodedFrames == 1`, `CodedFramesX == 3`, `Multitrack == 5`) and Enhanced RTMP audio (`SoundFormat == 9`, `SequenceStart == 0`, `Multitrack == 5`), matching `rs/moq-mux/src/container/flv/mod.rs:101-183` and `import.rs:355-580`.
  - For multitrack E-RTMP packets (`OneTrack`, `ManyTracks`, `ManyTracksManyCodecs`), parse the multitrack framing byte's inner packet type and walk all track entries; return `false` on truncated, malformed, or nested-multitrack payloads without panicking.
- **Bounded per-track `HeaderCache` (re-exported from `rs/moq-rtmp/src/lib.rs`)**:
  - Replace `moq-dev/obs` `ingest/src/cache.rs`'s `HeaderKey` / `snapshot` / `multitrack_first_track_id` (which only reads byte 6 and breaks on multi-track packets and HEVC -> AVC codec-switch ordering):
    - Key cached sequence headers by `(media kind, track_id)` (using default track ID `0` for legacy and single-track enhanced tags, and every parsed `track_id` across all tracks in multitrack packets), plus retained script metadata (`MessageKind::Data`, e.g. `onMetaData`) needed for replay.
    - Because entries are keyed by track ID (not codec), switching a track from HEVC to AVC (or legacy to enhanced) overwrites that track's stored header cleanly instead of replaying a stale header from the previous codec alongside the new one.
    - Walk every track in `ManyTracks` and `ManyTracksManyCodecs` sequence-start packets so every track's header is tracked accurately. When a multitrack sequence-start packet carries headers for multiple tracks, keep per-track state accurate without dropping later tracks or replaying stale headers from replaced tracks.
    - Enforce a documented 32-entry bound on cached headers (matching `moq-ingest`'s bound so a hostile or broken publisher cannot force unbounded memory via arbitrary track IDs).
    - Expose ergonomic update and snapshot/replay methods (e.g. `observe(&mut self, msg: &Message)` / `snapshot(&self)`) with private FLV parsing internals in `rs/moq-rtmp/src/flv.rs` (or a private module) so `kodecs-flv` can later back the parser without changing public API.

### 2. Verification and downstream follow-through

- **Unit and cross-check tests (`rs/moq-rtmp`)**:
  - Test legacy AVC/AAC, enhanced single-track (`avc1`, `hvc1`, `av01`, `vp09`, `Opus`, `mp4a`), all three multitrack layouts (`OneTrack`, `ManyTracks`, `ManyTracksManyCodecs`), HEVC -> AVC and AVC -> HEVC codec switches on the same track ID, the 32-entry bound, and truncated/malformed/nested-multitrack inputs.
  - Cross-check tests against `rs/moq-mux/src/container/flv/import.rs:414,548` (which walks all tracks) so `moq-rtmp`'s sequence-header and keyframe classification stays consistent with `moq-mux`'s FLV importer across single-track and multitrack fixtures.
- **Checks**: run `just check`, `just api-diff --deny` (strictly additive in `0.22.x`), and `just test interop --all` (required for gateway changes).
- **Downstream**: `moq-dev/obs` (`ingest-cache-upstream.md`, public repo) waits on this quest so `moq-ingest` can delete `ingest/src/cache.rs` and adopt `moq_rtmp::HeaderCache` and `Message` helpers.

Public API: additive `moq_rtmp::HeaderCache` plus `Message::is_video_keyframe()` and `Message::is_sequence_header()`; FLV parsing internals remain private. Wire: none.

## Closes

- [#13829](https://github.com/moq-dev/moq/issues/13829)

## Related

- [Spike: adopt kodecs-flv in moq-mux](/quest/0.24/kodecs-flv.md) - may later back `moq-rtmp`'s private FLV parsing internals without changing public API
