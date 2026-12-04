# [S] Check decoder support before waiting on a sibling broadcast in moq-ffi media subscribe

## Goal

`MoqVideoConsumer::subscribe` and `MoqAudioConsumer::subscribe` in `rs/moq-ffi` validate and open the decoder from catalog config before awaiting `broadcast.resolve_inner(reference)`, so callers walking ranked renditions (such as OBS MoQ Source) immediately get `Unsupported` for an unplayable codec instead of hanging on an unannounced sibling broadcast.

Non-goals: breaking public Rust, FFI, or C APIs, or double-opening hardware decoders.

## Plan

Found by open PR [moq-dev/moq#10319](https://github.com/moq-dev/moq/pull/10319) (`obs-moq-video/source`), tracked in [moq-dev/moq#10336](https://github.com/moq-dev/moq/issues/10336).

In `rs/moq-ffi/src/video.rs` (`MoqVideoConsumer::subscribe`) and `rs/moq-ffi/src/audio.rs` (`MoqAudioConsumer::subscribe`), `broadcast.resolve_inner(reference.as_deref()).await` runs before `moq_video::decode::Consumer::new` / `moq_audio::decode::Consumer::new`, even though both Rust crates already open their decoder from catalog config alone before subscribing to the track.

Steps:
- Add an internal or additive seam on `moq_video::decode::Consumer` and `moq_audio::decode::Consumer` (opening `Sink`/`Decoder` first, then subscribing once the sibling broadcast resolves) so hardware decoders are never opened twice.
- Update `rs/moq-ffi/src/video.rs` and `rs/moq-ffi/src/audio.rs` to open the decoder before `resolve_inner`, and check `rs/libmoq` for the same sibling-resolve ordering.
- Add unit tests confirming subscribing to an unsupported codec referencing an unannounced sibling fails immediately with `Unsupported`.

Public API: additive only (at most internal/additive Rust constructor). Wire: none.

## Related

- [OBS MoQ Source decodes video with moq-video](/quest/m3/obs-moq-video/source.md) - consumer walking ranked renditions

## Closes

- [#10336](https://github.com/moq-dev/moq/issues/10336)
