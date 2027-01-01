# [M] Expose a seekable MP4-to-broadcast importer in moq-mux

## Goal

Expose an additive, demand-driven seekable MP4-to-broadcast importer in `moq_mux::container::mp4` over `mp4::Reader<R: Read + Seek>` that shares `mp4::Import`'s canonical broadcast publishing (catalog publication, video-keyframe audio grouping (`AUDIO_GROUP` / `AUDIO_GROUP_FRAMES`), rotation, embedded CEA-608 captions, B-frame reorder hints, and `MAX_HELD_BYTES` / overflow guards) while supporting seek and loop resets with bounded memory on large non-faststart MP4s.

Non-goals: breaking `moq_mux::container::mp4::Import` or `mp4::Reader`'s existing public API (`phase = "additive"`), changing wire formats, loading full `mdat` boxes into memory, or adopting `kodecs-mp4` (deferred to `0.24`).

## Plan

Imported 2026-12-27 from [#14602](https://github.com/moq-dev/moq/issues/14602).

Decided 2026-12-27 (maintainer, `/quest-import` of [#14602](https://github.com/moq-dev/moq/issues/14602)): ✅ plan `[M]` in `0.22.x` as an additive demand-driven seekable importer over `mp4::Reader<R: Read + Seek>` sharing `mp4::Import`'s canonical publishing, audio grouping, metadata, and overflow guards, with seek/loop resets and parity tests against `mp4::Import` plus bounded-memory proof on large non-faststart files (rejected: deferring to `0.24` alongside `kodecs-mp4`; closing and keeping a duplicated importer in `moq-dev/studio`).

Verified locations on `origin/main`:

- `rs/moq-mux/src/container/mp4.rs:35-36`: public re-exports (`pub use import::{Finished, Import};` and `pub use index::{Config, Reader, Sample, Skipped, Track};`).
- `rs/moq-mux/src/container/mp4/import.rs`:
  - `Import` doc & struct (`lines 18-78`)
  - `Output::pull` (`lines 211-248`), enforcing `fmp4::MAX_HELD_BYTES`, tracking `followed` video `keyframes`, and overflow-checked `pts + duration` (`reached`)
  - `AUDIO_GROUP` (`1s`) and `AUDIO_GROUP_FRAMES` (`8`) constants (`lines 289-294`)
  - `Import::init` (`lines 515-575`): `Shared::from_traks` rotation publishing, `.mp4-v`/`.mp4-a` track setup, `Captioned::new` CEA-608 caption setup
  - `Import::publish` (`lines 585-730`): clock anchoring (`ANCHOR_DEPTH`), video-keyframe audio alignment (`at_or_before`, `AUDIO_GROUP`, `AUDIO_GROUP_FRAMES`), B-frame reorder hints (`declared.edit.presentation_start()`), caption emission, and `Frame` writes
- `rs/moq-mux/src/container/mp4/index.rs`:
  - `Reader<R>` struct (`lines 31-37`), `Reader::new` & `Reader::read` (`lines 118-215`), and `Declared::present` (`lines 1027-1051`)

### Design and implementation

1. **Preserve internal publishing metadata on `mp4::Reader<R>` / `Track`**:
   - Keep `Reader::new` and `Track`'s public surface unchanged (`phase = "additive"`), and retain the `pub(super)` metadata `mp4::Import::init` reads from `moov.atom.trak` and `Declared`:
     - Shared display rotation (`Shared::from_traks(...)`),
     - Per-track CEA-608 caption descriptor (so `Captioned` attaches identically for H.264/H.265 tracks),
     - Per-track `presentation_start: u64` (`declared.edit.presentation_start()`) for B-frame reorder delay calculation.
   - Enforce `sample.size as usize > fmp4::MAX_HELD_BYTES` before reading/allocating a sample payload in the seekable importer (and reuse overflow-checked `pts.checked_add(u64::from(sample.duration))` and `offset.checked_add(u64::from(sample.size))`).
2. **Extract shared publishing & audio-grouping core from `mp4/import.rs`**:
   - Factor the canonical track-publishing state machine out of `mp4::Import` into a shared internal helper so streaming `Import` and the seekable importer execute the exact same logic (no drift):
     - Catalog reservation, `Shared` rotation publication, `.mp4-v`/`.mp4-a` track creation, and `Captioned` attachment,
     - `at_or_before` timestamp comparison, video-keyframe audio alignment (`follows`, `exhausted`, `AUDIO_GROUP`, `AUDIO_GROUP_FRAMES`),
     - B-frame reorder delay (`pts - max(dts, presentation_start)`) and `Frame` / caption emission.
   - Keep `mp4::Import`'s existing streaming behavior unchanged.
3. **Expose the additive demand-driven seekable importer**:
   - Export a new type in `moq_mux::container::mp4` (e.g. `SeekImport<R, E = ()>` or `Stream<R, E = ()>`, following `mp4.rs` naming conventions and re-exported beside `Import` and `Reader`), constructed from `mp4::Reader<R>`, `moq_net::broadcast::Producer`, and `crate::catalog::Reserved<E>` (plus optional `.with_timebase(...)` matching `Import::with_timebase`).
   - Walk indexed tracks in presentation/decode order on demand (e.g. `step(&mut self) -> Result<Option<Timestamp>>` / `advance_to(&mut self, until: Timestamp)` or chunked pull), reading only one sample's bytes at a time via `Reader::read` so callers pace playback without buffering unbounded frames.
   - Support seek and loop resets (`seek(&mut self, at: Duration)` / `reset(&mut self)`):
     - Seek video tracks to the latest keyframe at or before the target presentation time (matching `Reader`'s keyframe/edit semantics) and align audio cursors to the corresponding presentation time,
     - Reset per-track group/keyframe alignment state cleanly (`follows`, `group`, caption scanner state) and support continuous monotonic timestamp shifting across loops so a looping broadcast never reuses or rewinds published timestamps (preserving the immutable-identity invariant in `AGENTS.md`),
     - Provide `finish(self)` / `finish_partial(self)` and `into_reader(self) -> Reader<R>` so callers can cleanly end tracks or reclaim the reader.
4. **Tests and verification**:
   - **Parity tests**: feed faststart MP4 fixtures (video-only, audio-only, A/V with B-frames, edit lists, rotated video, CEA-608 captions, and audio extending past video end) through both `mp4::Import` and the new seekable importer and assert identical catalog entries, group boundaries (keyframe flags), frame timestamps, durations, reorder/jitter hints, and payloads.
   - **Non-faststart & bounded-memory tests**: synthesize a non-faststart MP4 with >64 MiB of `mdat` before `moov` (which `mp4::Import` rejects with `MediaBeforeMoov`) and verify the seekable importer indexes via seek, publishes cleanly, and holds bounded memory while stepping through samples (no full-file buffering).
   - **Seek, loop, and adversarial tests**: cover mid-stream seek to keyframe, loop reset with monotonic timestamps and clean audio group boundaries, malformed/overflowing sample sizes (`> MAX_HELD_BYTES`, `pts + duration` overflow, out-of-range offsets), and clean `finish` / `finish_partial`.
   - Run `just rs fast moq-mux`, `just api-diff --deny --changed=origin/main`, and `just check`.

Public API: additive (new seekable importer type exported from `moq_mux::container::mp4`; no breaking change to `Import`, `Reader`, `Track`, or `Sample`). Wire: none.

## Closes

- [#14602](https://github.com/moq-dev/moq/issues/14602)

## Related

- [Adopt kodecs-mp4 in moq-mux](/quest/0.23.x/kodecs-mp4.md) - upstream pure-ISOBMFF extraction deferred to `0.24`; any shared helper stays in `moq-mux`'s MoQ adapter layer
- [Carry video rotation in fMP4 Muxer (HLS export) and mp4 Reader](/quest/0.24/hls-and-mp4-reader-rotation.md) - exposes per-track `mp4::Track::rotation` publicly in `0.24`
