# [M] Report audio decoder's resolved PCM rate and layout in moq-ffi and wrappers

## Goal

`moq-ffi`, `libmoq`, and all language wrappers (Python, Kotlin, Swift, Go, Dart, C/C++, OBS) expose the audio decoder's resolved native output sample rate and channel layout additively, so callers leaving output format unset play at the right speed and channels even when decoded output differs from the catalog. Non-goals: breaking existing binding APIs during `phase = "additive"`.

## Plan

Follow-up from [moq-dev/moq#10170](https://github.com/moq-dev/moq/pull/10170#issuecomment-7471376001), which narrowed Media Foundation to config-signaled HE-AAC until bindings can observe the decoder's resolved native format.

Decided 2026-12-06 (maintainer, `/quest-import` of [moq-dev/moq#10934](https://github.com/moq-dev/moq/issues/10934)): ✅ add getters (`sample_rate` and `channels`/layout) on `MoqAudioConsumer` (mirrored as C functions in `libmoq` and across every language wrapper), keeping `MoqAudioFrame` untouched so the change is 100% additive during `phase = "additive"` (rejected: adding fields to `MoqAudioFrame` and the C frame struct, which is a breaking ABI/API change that would wait for `0.23.0`).

- Mirror `moq_audio::decode::Consumer::sample_rate()` and `layout()` on `MoqAudioConsumer` (`rs/moq-ffi/src/audio.rs`, alongside `delay()`) and on `libmoq`'s audio consumer (`rs/libmoq/src/audio.rs`).
- Propagate the new getters across every wrapper per Cross-Package Sync: Python (`py/moq-rs`), Kotlin, Swift, Go, Dart, C/C++, and the OBS plugin.
- Add an integration test decoding a stream whose resolved format differs from the catalog (such as implicit-SBR HE-AAC) and verifying the getters report the resolved rate and channel count/layout.
- Run `just test interop --all` as required for `moq-ffi` changes.

Public API: additive getters on audio consumer handles across `moq-ffi`, `libmoq`, and wrappers. Wire: none.

## Closes

- [#10934](https://github.com/moq-dev/moq/issues/10934)

## Related

- [Media Foundation decode](/quest/m3/audio-decode-mediafoundation.md) - narrowed to config-signaled HE-AAC pending this
- [AudioToolbox decode](/quest/m3/audio-decode-audiotoolbox.md) - resolves HE-AAC SBR in band
