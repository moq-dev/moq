# [XS] Align Start::Oldest and moq_delay::max_us docs with Delay::max behavior

## Goal

Align `Start::Oldest` and `moq_delay::max_us` documentation across `moq-video`,
`moq-audio`, `libmoq` (and its generated `moq.h`), and `moq-ffi` with runtime
behavior so callers are told that `Start::Oldest` reaches back only as far as
`delay.max` allows and must set `max` to unlimited (`None` / `max_unlimited`)
to decode every cached group.

Non-goals: changing runtime semantics of `Start::Oldest` or `Delay`, or
touching `moq_net::track::Start::Oldest` or JS APIs (which are already
accurate).

## Plan

Decided 2026-12-06 (maintainer, `/quest-import` of
[moq-dev/moq#10792](https://github.com/moq-dev/moq/issues/10792)): ✅ docs-only
fix across all four crates (rejected: changing runtime so `Start::Oldest`
implies unlimited `delay.max`, which would break callers relying on `max` to
bound initial catch-up).

Guidance:

- Runtime behavior verified in `rs/moq-mux/src/container/consumer.rs:404-453`:
  `Delay::default()` has `min: None, max: Some(Duration::ZERO)`, and
  `Delay::subscription` rewrites `Start::Oldest` + `min: None` + `max: Some(d)`
  to `Start::Live { min: Some(d), max: Some(d) }`. Only `max: None`
  (`max_unlimited = true` in C) subscribes to unbounded history.
- Update the contradicting doc comments in:
  - `rs/moq-video/src/decode/consumer.rs:61-68,121`
  - `rs/moq-audio/src/decode/consumer.rs:67,128-129`
  - `rs/libmoq/src/decode.rs:31-33`, `rs/libmoq/src/video.rs:201-204`,
    `rs/libmoq/src/audio.rs:161-164`, and `rs/libmoq/src/api.rs:928-930`
    (`moq_delay::max_us` currently states "It bounds lateness, never the
    start", which is false when `min_stated` is `false`), then regenerate
    `moq.h` via `just fix`
  - `rs/moq-ffi/src/media.rs:27-31`, `rs/moq-ffi/src/audio.rs:247,254`, and
    `rs/moq-ffi/src/video.rs:987,1002`

Public API: none (documentation and generated header comments only).
Wire: none.

## Closes

- [#10792](https://github.com/moq-dev/moq/issues/10792)
