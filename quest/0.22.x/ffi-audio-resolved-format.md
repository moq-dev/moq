# [M] Report audio decoder's resolved PCM rate and layout in moq-ffi and wrappers

## Goal

`moq-ffi`, `libmoq`, and all retained language wrappers (Python, Kotlin, Swift, Go, C/C++, OBS) expose the audio decoder's resolved native output sample rate and channel layout additively, so callers leaving output format unset play at the right speed and channels even when decoded output differs from the catalog. Non-goals: breaking existing binding APIs or C structs during `phase = "additive"`.

## Plan

Follow-up from [moq-dev/moq#10170](https://github.com/moq-dev/moq/pull/10170#issuecomment-7471376001) (Media Foundation decode) and [moq-dev/moq#10837](https://github.com/moq-dev/moq/pull/10837) (AudioToolbox decode), where `#10170` narrowed Media Foundation to config-signaled HE-AAC until bindings can observe the decoder's resolved native format.

Decided 2026-12-06 (maintainer, `/quest-import` of [moq-dev/moq#10934](https://github.com/moq-dev/moq/issues/10934)): ✅ add getters (`sample_rate` and `channels`/layout) on `MoqAudioConsumer` (mirrored as C functions in `libmoq` and across every language wrapper), keeping `MoqAudioFrame` and `moq_audio_read` untouched so the change is 100% additive during `phase = "additive"` (rejected: adding fields to `MoqAudioFrame` and the C frame struct, which is a breaking ABI/API change that would wait for `0.23.0`).

- Mirror `moq_audio::decode::Consumer::sample_rate()` and `layout()` on `MoqAudioConsumer` (`rs/moq-ffi/src/audio.rs`, alongside `delay()`).
- In `libmoq` (`rs/libmoq/src/audio.rs:378-419`), a C caller may retain a delivered `read_id` and process its samples after the terminal callback (after the consumer handle has been removed). Store the resolved `(sample_rate, channels)` alongside `(read, delay)` in `State::lock().audio.reads` and expose an additive `libmoq` format query keyed by `read_id` (valid until `read_free`, preserving `moq_audio_read`'s existing C struct layout) in addition to consumer-level getters if useful.
- Propagate the new getters across every retained wrapper per Cross-Package Sync: Python (`py/moq-rs`), Kotlin, Swift, Go, C/C++, and the OBS plugin.
- Test cross-platform with an AAC-LC fixture whose catalog `sample_rate` or `channel_count` disagrees with its `AudioSpecificConfig` (since `symphonia` resolves the true rate/channels from the config at `rs/moq-audio/src/decode/backend/symphonia.rs:50-51`, whereas `Consumer` fixes its output rate at open and `symphonia` decodes in-band SBR at the core rate), plus config-signaled HE-AAC on platform backends once merged.
- Run `just test interop --all` as required for `moq-ffi` changes.

Public API: additive getters on audio consumer handles (and read-ID format query in `libmoq`) across `moq-ffi`, `libmoq`, and wrappers. Wire: none.

## Closes

- [#10934](https://github.com/moq-dev/moq/issues/10934)
