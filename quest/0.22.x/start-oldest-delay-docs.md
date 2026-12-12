# [S] Align Start::Oldest and Delay::max docs with runtime behavior across crates and bindings

## Goal

Align `Start::Oldest`, `MoqDelay.max`, and `moq_delay::max_us` documentation
across `moq-video`, `moq-audio`, `libmoq` (and its generated `moq.h`),
`moq-ffi`, the language wrappers, and `doc/lib/` guides with runtime behavior
so callers are told that `Start::Oldest` reaches back only as far as
`delay.max` allows and how each binding requests an unlimited maximum delay
(`None` / `null` / `nil` / `max_unlimited = true`, with `min` unset, since any
`min` turns `Start::Oldest` into `Start::Live`) to decode every cached group.

Non-goals: changing runtime semantics of `Start::Oldest` or `Delay`, or
touching `moq_net::track::Start::Oldest` or JS APIs (which are already
accurate).

## Plan

Decided 2026-12-06 (maintainer, `/quest-import` of
[moq-dev/moq#10792](https://github.com/moq-dev/moq/issues/10792)): ✅ docs-only
fix across all four crates and their binding docs (rejected: changing runtime
so `Start::Oldest` implies unlimited `delay.max`, which would break callers
relying on `max` to bound initial catch-up).

Guidance:

- Runtime behavior verified in `rs/moq-mux/src/container/consumer.rs:404-453`:
  `Delay::default()` has `min: None, max: Some(Duration::ZERO)`, and
  `Delay::subscription` rewrites `Start::Oldest` + `min: None` + `max: Some(d)`
  to `Start::Live { min: Some(d), max: Some(d) }`. Only `max: None`
  (`max_unlimited = true` in C) subscribes to unbounded history.
- Update the contradicting doc comments and guides in:
  - Rust media crates: `rs/moq-video/src/decode/consumer.rs:61-68,121` and
    `rs/moq-audio/src/decode/consumer.rs:67,128-129`.
  - `libmoq`: `rs/libmoq/src/decode.rs:31-33`, `rs/libmoq/src/video.rs:201-204`,
    `rs/libmoq/src/audio.rs:161-164`, and `rs/libmoq/src/api.rs:928-930`
    (`moq_delay::max_us` currently states "It bounds lateness, never the
    start", which is false when `min_stated` is `false`), then regenerate
    `moq.h` via `just fix`.
  - `moq-ffi`: `rs/moq-ffi/src/consumer.rs:38-46` (`MoqDelay.max` also states
    "It bounds lateness only, never the start"), `rs/moq-ffi/src/media.rs:27-31`,
    `rs/moq-ffi/src/audio.rs:247,254`, and `rs/moq-ffi/src/video.rs:987,1002`.
  - Language wrappers: `go/wrapper/records.go:93` (`Delay.Max`),
    `go/wrapper/media/media.go:466-469` (`DecodeStartOldest`),
    `go/wrapper/audio/audio.go:94-98`, `go/wrapper/video/video.go:95-99`,
    `py/moq-rs/moq/audio.py:95`, and `py/moq-rs/moq/video.py:113`.
  - Binding guides (each currently says "A decoder reads everything the track
    still holds"): `doc/lib/c/index.md:139`, `doc/lib/cpp/index.md:118`,
    `doc/lib/go/index.md:132`, `doc/lib/kt/index.md:132`,
    `doc/lib/py/index.md:120`, and `doc/lib/swift/index.md:106` (Dart docs
    dropped per [moq-dev/moq#11332](https://github.com/moq-dev/moq/pull/11332)). State in each how to request an unlimited
    maximum delay.

Public API: none (documentation and generated header comments only).
Wire: none.

## Closes

- [#10792](https://github.com/moq-dev/moq/issues/10792)
