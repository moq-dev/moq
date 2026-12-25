# [S] Hand-written wrappers reach every FFI item

## Goal

The Python, Go, Swift, and Kotlin wrappers each fail a test when a moq-ffi
record, enum, or handle has no wrapper path. Today Python, Go, and Swift
hand-wrap 3,000 to 5,000 lines each, and Kotlin's `all public ffi records and
handles have aliases` test (`SmokeTest.kt`) constructs a fixed list, so a new
record without an alias still passes. Parity depends on review.

## Plan

Found by the 2026-11-07 API shape audit (bindings). Generate the list of
FFI items from `kixel-ai/rattle2` `snek ffi` v2 (`quest/m18/README.md`), and
have each wrapper's test check it against the wrapper's public types, with an
explicit allowlist for items a wrapper deliberately hides. Kotlin's fixed list
moves to the shared one.

Decided 2026-12-25 (maintainer, `/quest-import` of [moq-dev/moq#13782](https://github.com/moq-dev/moq/issues/13782)): ✅ retire `quest/0.23/ffi-exporter.md` and gate exporter-dependent binding-coverage generation behind `kixel-ai/rattle2` `snek ffi` v2 (`quest/m18/README.md`) (rejected: building a throwaway UniFFI metadata generator now; keeping `rust2`'s `ffi-exporter`).

## Required

- [Migrate moq-ffi off UniFFI to rattle2 snek ffi v2](/quest/parked/snek-ffi-v2.md) - replaces UniFFI so the FFI item list is emitted directly from `snek ffi` v2
