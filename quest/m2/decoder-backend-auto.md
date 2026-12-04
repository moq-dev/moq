# [S] One spelling of the automatic video codec backend in FFI

## Goal

The FFI video encoder and decoder select their backend the same way, with one spelling of "automatic", in `moq-ffi`, `libmoq`, and every binding.

## Plan

Decided 2026-12-03 (maintainer, 0.22 API review https://github.com/moq-dev/moq/pull/10380, decision 7): ✅ make `MoqVideoEncoderOutput.backend` and `MoqVideoDecoderOutput.backend` consistent, whichever is easiest: either both a plain enum defaulting to `Auto`, or both `Option` with `None` meaning automatic and no `Auto` variant. Both must match.

- Today the encoder's `backend: MoqVideoEncoderBackend` is required with an `Auto` variant, while the decoder's [`backend: Option<MoqVideoDecoderBackend>`](/rs/moq-ffi/src/video.rs) has both `None` and `Auto`, repeated in Go's nil and `AutoDecoder()`. Changing only the decoder to a plain enum defaulting to `Auto` is likely the smaller diff.
- Update `rs/libmoq/src/video.rs` (C keeps `AUTO = 0` for zeroed structs) and the wrappers: `go/wrapper/video/video.go`, `py/moq-rs/moq/video.py` (and `tests/test_local.py`), `swift/Sources/Moq/Video.swift`, `kt/moq/src/jvmAndAndroidMain/kotlin/dev/moq/video/Video.kt`, `dart/moq/lib/video.dart`.
- Run `just test interop --all`.

Public API: breaking in `moq-ffi` and each binding's decoder options; unreleased since decoder backend selection is new in 0.22. Sync: `moq-ffi`, `libmoq`, and every binding in one PR; no Rust or JS crate API change.
