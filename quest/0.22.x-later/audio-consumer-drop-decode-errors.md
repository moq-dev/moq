# [S] moq-audio decode::Consumer drops codec-rejected packets

## Goal

`moq_audio::decode::Consumer::read` absorbs a codec-rejected packet itself (warning once per consecutive run and letting the consumer's existing hole path conceal it or emit `Read::Gap`) and deletes the `Error::Decode` match arms in `libmoq`, `moq-cli`, and `moq-ffi`, so callers obey `AGENTS.md`'s "Never match on errors" rule and one bad packet never ends playback. Non-goals: hiding fatal track/backend errors or changing `Decoder::decode`'s raw error return.

## Plan

Raised in review of [moq-dev/moq#10837](https://github.com/moq-dev/moq/pull/10837). Today `rs/libmoq/src/audio.rs`, `rs/moq-cli/src/play/media.rs`, and `rs/moq-ffi/src/audio.rs` (in `#10837`) each match `moq_audio::Error::Decode(_)` and duplicate warn-once-per-run logging.

Decided 2026-12-06 (maintainer, `/quest-import` of [moq-dev/moq#10936](https://github.com/moq-dev/moq/issues/10936)): ✅ drop rejected packets inside `decode::Consumer`, warn once per consecutive run, and report un-concealed dropped spans as `Read::Gap` (rejected: silently advancing without reporting the break).

- In `rs/moq-audio/src/decode/consumer.rs:602-608`, catch per-packet decode rejections (`Error::Decode`, plus `Error::Misaligned` for malformed PCM packets, updating the two existing tests at `consumer.rs:1424` and `:1468` if PCM misaligned packets are treated as per-packet refusals) inside `read()`, increment `self.stats.errors`, warn once per consecutive run, and continue the loop.
- Do **not** push an extra `Read::Gap` directly on rejection: because `self.decode(...)` fails before `self.next_start` advances (`consumer.rs:711`), the next arriving packet enters the existing undeclared-hole path (`consumer.rs:572-600`), which already conceals the refused span (Opus) or emits a single `Read::Gap` for it. Pushing a second gap on rejection would emit two breaks for one dropped packet.
- Delete the `Error::Decode` match arms and duplicated warn-once state from `rs/libmoq/src/audio.rs`, `rs/moq-cli/src/play/media.rs`, and `rs/moq-ffi/src/audio.rs` (coordinate with `#10837` if still open).
- Add unit tests in `moq-audio` proving a rejected packet produces a single `Read::Gap` (or Opus concealment) and subsequent packets decode normally without returning `Err`.

Public API: behavioral refinement on `moq_audio::decode::Consumer::read` (no signature break). Wire: none.

## Closes

- [#10936](https://github.com/moq-dev/moq/issues/10936)
