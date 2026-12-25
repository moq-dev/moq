# [S] Preserve catalog interlaced flag across MoqVideo and FFI wrappers

## Goal

`MoqVideo` and every shipping FFI wrapper preserve the catalog `interlaced` flag in both directions in `0.23` so binding video playback honors catalog-only interlaced signalling.

## Plan

Imported 2026-12-15 (agreed in [moq-dev/moq#11889](https://github.com/moq-dev/moq/pull/11889)). `MoqVideo` in `rs/moq-ffi/src/media.rs` omits `interlaced`, so `convert_catalog` drops `config.interlaced` and `video_config` (`rs/moq-ffi/src/video.rs`) reconstructs `VideoConfig` with `interlaced = false`, causing automatic deinterlacing to miss catalog-only interlaced sources. Because adding a field to an exported UniFFI record breaks existing constructors, this lands in `0.23`.

- Add `pub interlaced: bool` to `MoqVideo` (`rs/moq-ffi/src/media.rs`) and wire it in both `convert_catalog` and `video_config` (`rs/moq-ffi/src/video.rs`).
- Regenerate UniFFI bindings and update every shipping language wrapper together (Python, Go, Kotlin, Swift, C, C++) per `AGENTS.md` Cross-Package Sync. (`libmoq` is excluded because [c-retire](/quest/parked/c-retire.md) freezes it to bug fixes only.)
- Add round-trip tests for both `interlaced = true` and `interlaced = false` using identical progressive H.264 bitstream headers, verifying decoder selection observes the catalog-only interlaced flag.
- Run `just test interop --all` alongside `just check`.

Public API: breaking addition of `interlaced: bool` on `MoqVideo` and all language wrappers in `0.23`. Wire: none (`hang` catalog already carries `interlaced`).

## Closes

- [#12017](https://github.com/moq-dev/moq/issues/12017)
