# [M] Carry AudioConfig preference for HLS DEFAULT=YES audio selection

## Goal

`AudioConfig` carries `preference: i32` across Rust, JS, bindings, and the hang draft in `0.23` so HLS `DEFAULT=YES` audio retains default selection over higher-bitrate alternatives while preserving explicit viewer choices.

## Plan

Imported 2026-12-15 (follow-up from [moq-dev/moq#11922](https://github.com/moq-dev/moq/pull/11922)). In `0.22.x`, live HLS masters default to the first rendition per codec group ranked purely by quality, so a bitrate change can flip the default audio language away from `DEFAULT=YES`.

- Mirror `VideoConfig::preference: i32` onto `AudioConfig` across Rust (`rs/hang/src/catalog/audio/mod.rs`), JS (`js/hang/src/catalog/audio.ts`), and `rs/moq-ffi/` plus active language wrappers (Python, C++, C; keeping frozen Go, Kotlin, and Swift compiling against the updated `MoqAudio` record per `AGENTS.md`). Keep the same signed 32-bit range and omit zero (the default) on the wire.
- Move `preference` from video-only extensions to `CommonExtensions` in `drafts/draft-lcurley-moq-hang.md` (omitting default `0`), listing text under the existing `CommonExtensions` exceptions so text selection stays unchanged and clarifying that audio `preference` ranks after explicit viewer track and language preferences.
- Assign a higher `preference` on import in `rs/moq-hls/src/import.rs` for explicit HLS `DEFAULT=YES` audio renditions, including in-band/muxed audio.
- After explicit viewer track or language preferences, rank eligible audio renditions in Rust (`Audio::ranked`) and JS (`@moq/hang` / `@moq/watch`) by descending `preference`, then existing quality criteria.
- Add tests covering a lower-bitrate `DEFAULT=YES` rendition (e.g. Spanish) against a higher-bitrate alternative (e.g. English) across changing bitrate estimates, ties, catalogs without preferences, and explicit viewer overrides. Run `just test interop --all`. (`libmoq` is excluded because [c-retire](/quest/parked/c-retire.md) freezes it to bug fixes only.)

Public API: additive `preference: i32` on `#[non_exhaustive]` `hang::catalog::AudioConfig` and optional `preference` on JS `AudioConfigSchema`; breaking record field addition on UniFFI `MoqAudio` and active language wrappers (`py/`, `cpp/`, `c/`) in `0.23` (keeping frozen `go/`, `swift/`, and `kt/` compiling). Wire: additive optional `preference` field in `hang` audio catalog entries (draft updated in the same PR).

## Closes

- [#12021](https://github.com/moq-dev/moq/issues/12021)
