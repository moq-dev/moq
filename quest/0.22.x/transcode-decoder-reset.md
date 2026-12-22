# [S] Reset transcode decoder on group errors instead of reopening

## Goal

A corrupt source group in `moq-transcode` costs only that group, without opening a new hardware decoder session unless the existing one cannot be reset.

## Plan

Decided 2026-12-21 (maintainer, `/quest-import` of [moq-dev/moq#12809](https://github.com/moq-dev/moq/issues/12809)):
- ✅ Reset the existing decoder after a failed group and reopen only if the reset fails (rejected: backoff on corrupt groups, which would drop subsequent good groups after one corrupt packet; folding into [moq-dev/moq#11257](https://github.com/moq-dev/moq/pull/11257), replaced by [moq-dev/moq#12845](https://github.com/moq-dev/moq/pull/12845); closing).
- ✅ Drop the issue's second proposal, an NVDEC input byte cap: MoQ already refuses frames over 32 MiB (`rs/moq-net/src/model/group.rs:57`, `MAX_CACHE_BYTES`), and no driver limit or failure was cited.

Background: [moq-dev/moq#9706](https://github.com/moq-dev/moq/pull/9706) introduced `decoder = None` on any group error in `rs/moq-transcode/src/feed.rs:446-452`, forcing a fresh hardware decoder session on the next group. Open PR [moq-dev/moq#12845](https://github.com/moq-dev/moq/pull/12845) (replacing [moq-dev/moq#11257](https://github.com/moq-dev/moq/pull/11257)) (`feat(transcode): opt-in decoder pool and warm encoders`) changes how decoders are opened and pooled; if it lands first, coordinate reset-vs-discard with its pool return path.

Guidance:

1. **Distinguish container parse errors from decoder errors (`rs/moq-transcode/src/feed.rs`)**:
   - In `decode_group` (`rs/moq-transcode/src/feed.rs:514-561`), a `container.decode(wire)` failure (`:535`) never submits corrupt bytes to the decoder. If no frames from that group were submitted yet, keep the decoder untouched; if earlier frames of that group were already decoded before the container error, discard buffered state via `S::lost(decoder)` (the same path used for a lost group read) without reopening.
   - On a decoder error (`S::decode` or `S::boundary` failing), call `S::lost(decoder)` (`VideoConfig::lost` at `:179-184` flushes and drains `moq_video::decode::Sink`; `AudioConfig::lost` at `rs/moq-transcode/src/audio/codec.rs:302-304` calls `decoder.reset()`) and only drop the decoder (`decoder = None`) so the next group reopens it if that reset fails. Update the comment at `rs/moq-transcode/src/feed.rs:446-452` (and keep `revive` at `:283` behavior consistent).
2. **Audit and verify post-error `flush()` across every `moq-video` backend**:
   - Do not assume every backend under `rs/moq-video/src/decode/backend/` can cleanly flush and decode a subsequent clean IDR after a decode error: `nvdec.rs:265` replaces the parser while keeping the cuvid decoder, but inspect and test each backend (`nvdec`, `vaapi`, `videotoolbox`, `mediafoundation`, `mediacodec`, `v4l2`, `openh264`, `vpx`, `kodecs_h264`) for stale DPB/timestamp/error state after an error.
   - Fix backends whose `flush()` fails to clear post-error state, or make them return an error from `flush()` so `moq-transcode` falls back to reopening cleanly rather than wedging subsequent groups.
3. **Tests**:
   - Add a `moq-transcode` feed test verifying that a corrupt source group (both a container parse failure and a decoder failure) emits `Item::Lost`, reuses the existing decoder (no reopen) when reset succeeds, decodes the following clean group normally, and reopens only when reset fails.
   - Add `moq-video` decode tests feeding corrupt bitstream bytes followed by `flush()` and a clean keyframe group on the available backends in CI.

Public API: none. Wire: none.

## Closes

- [#12809](https://github.com/moq-dev/moq/issues/12809)
