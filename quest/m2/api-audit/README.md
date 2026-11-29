# Pre-0.22 public API audit fixes

## Goal

Every breaking public API shape fix, cross-language mismatch, and leaky or misnamed export approved in the pre-`0.22.0` API audit lands across Rust, TypeScript, `moq-ffi`, `libmoq`, and all language bindings before `main` cuts into `release`, while non-breaking bug and validation fixes ship in `m3`.

## Plan

Decided 2026-11-28 (maintainer, `/quest-plan` of the pre-`0.22.0` full-codebase API audit):

- ✅ Plan breaking API changes in `m2` and non-breaking bug or validation fixes in `m3` (rejected: `m2` breaking only; only high-severity foot-guns in `m2`; Drop).
- ✅ Keep `MoqTrackInfo.max_age` and `MoqDelay.max` as `Option<Duration>` where `None` means unlimited (rejected: replacing with an explicit enum).
- ✅ Defer splitting `moq-tokio`'s binary/ops scaffolding (`cli`, `jemalloc`, `panic`, `watch`, `secret`) into an internal crate to [moq-tokio-bin-split](/quest/m3/moq-tokio-bin-split.md) in `m3` (rejected: splitting before `0.22.0`).
- Existing quests already own overlapping work and are not duplicated here: [api-review](/quest/m3/release/api-review.md), [grant-alias-delete](/quest/m4/grant-alias-delete.md), [ffi-exporter](/quest/m3/ffi-exporter.md), [serve-session-errors](/quest/m3/serve-session-errors.md), [obs-and-dart-polish](/quest/m3/obs-and-dart-polish.md), [error-matches](/quest/m3/error-matches.md), [hang04-validation-parity](/quest/m3/hang04-validation-parity.md), [wire-and-transport-polish](/quest/m3/wire-and-transport-polish.md), and [js-media-edge-cases](/quest/m3/js-media-edge-cases.md).

## Related

- [API shape review before the cut](/quest/m3/release/api-review.md) - recurring post-m2 API shape gate
- [Non-breaking Rust and FFI fixes from the pre-0.22 API audit](/quest/m3/api-audit-rust-and-ffi-fixes.md) - non-breaking Rust, FFI, and C++ fixes from the same audit
- [Non-breaking JS fixes from the pre-0.22 API audit](/quest/m3/api-audit-js-fixes.md) - non-breaking TypeScript and browser fixes from the same audit
- [Split moq-tokio binary scaffolding into an internal crate](/quest/m3/moq-tokio-bin-split.md) - deferred moq-tokio split
