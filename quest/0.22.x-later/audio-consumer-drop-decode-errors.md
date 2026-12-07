# [S] moq-audio decode::Consumer drops codec-rejected packets

## Goal

`moq_audio::decode::Consumer::read` absorbs a codec-rejected packet itself (warning once per consecutive run and emitting `Read::Gap` when un-concealed) and deletes the `Error::Decode` match arms in `libmoq`, `moq-cli`, and `moq-ffi`, so callers obey `AGENTS.md`'s "Never match on errors" rule and one bad packet never ends playback. Non-goals: hiding fatal track/backend errors or changing `Decoder::decode`'s raw error return.

## Plan

Raised in review of [moq-dev/moq#10837](https://github.com/moq-dev/moq/pull/10837). Today `rs/libmoq/src/audio.rs`, `rs/moq-cli/src/play/media.rs`, and `rs/moq-ffi/src/audio.rs` (in `#10837`) each match `moq_audio::Error::Decode(_)` and duplicate warn-once-per-run logging.

Decided 2026-12-06 (maintainer, `/quest-import` of [moq-dev/moq#10936](https://github.com/moq-dev/moq/issues/10936)): ✅ drop the rejected packet inside `decode::Consumer`, warn once per run of consecutive rejections, and emit `Read::Gap` for its span when nothing conceals it (rejected: dropping silently and reading on, which hides the timeline break from playout/sync).

- Teach `moq_audio::decode::Consumer` (`rs/moq-audio/src/decode/consumer.rs`) to absorb per-packet decode rejections, log a single warning per run of rejections, and emit `Read::Gap` when the span is known and un-concealed, while still propagating fatal track/backend errors.
- Delete the `Error::Decode` match arms and duplicated warn-once state from `rs/libmoq/src/audio.rs`, `rs/moq-cli/src/play/media.rs`, and `rs/moq-ffi/src/audio.rs` (coordinate with `#10837` if still open).
- Add unit tests in `moq-audio` proving a rejected packet produces `Read::Gap` (or recovers cleanly) and subsequent packets decode normally without returning `Err`.

Public API: behavioral refinement on `moq_audio::decode::Consumer::read` (no signature break). Wire: none.

## Closes

- [#10936](https://github.com/moq-dev/moq/issues/10936)
