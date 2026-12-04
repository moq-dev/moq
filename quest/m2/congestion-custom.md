# [S] An application installs its own congestion controller

## Goal

A Rust application using moq-tokio runs a congestion controller of its own
on every QUIC connection by setting
`moq_tokio::quic::CongestionControl::Custom(Arc<dyn kongest::Factory + Send + Sync>)`
in place of a named algorithm, so nobody vendors moq-tokio to install one.
kuic stays hidden: the variant names only `kongest`'s published `Factory`
trait, which the application implements by depending on `kongest` itself.

Non-goals: no CLI, TOML, or environment form (a controller has no text
form), no moq-ffi binding constructor (a per-packet callback across FFI costs
too much), and nothing in moq-uring, whose config already takes a factory
(`rs/moq-uring/src/quic/driver/mod.rs`).

## Plan

Decided 2026-12-04 (maintainer, `/quest-plan`):

- ✅ Restore an application-supplied controller for Rust users of moq-tokio
  (rejected: upstreaming every controller as a named variant, keeping
  [moq-dev/moq#8944](https://github.com/moq-dev/moq/pull/8944)'s rule;
  binding callbacks; dropping it). #8944 deleted
  `quic::Config::controller` from
  [moq-dev/moq#7467](https://github.com/moq-dev/moq/pull/7467) because it
  published `kongest::Controller` as a plugin interface while that trait was
  still moving and nothing used it. Since then the trait has not changed and
  kongest publishes it at 0.1, and kuic's `transport::Config::congestion`
  already takes any factory; a downstream user now vendors moq-tokio to run
  their own.
- ✅ No kuic in moq-tokio's API for this (rejected: accepting a whole
  `kuic::transport::Config`, which couples moq-tokio to every kuic knob).
  `kongest` becomes a public dependency of moq-tokio.
- ✅ A variant of `CongestionControl`, so one field says which controller
  runs (rejected: a `Client`/`Server` builder method, or the old
  `quic::Config::controller` field beside `congestion_control`; either leaves
  two sources that must refuse each other when both are set). Breaking, since
  the enum loses `Copy` and its derived `Eq`/`Hash`, so it lands before the
  `0.22.0` cut.

Guidance for the PR:

- The variant is `Custom(Arc<dyn kongest::Factory + Send + Sync>)`; the
  enum's "a new algorithm joins as a variant named after it" stays true for
  algorithms moq-tokio ships. `Resolved::congestion_control` carries it to
  both backends through the existing `From<CongestionControl>` for the
  factory (`rs/moq-tokio/src/quic.rs`, applied in
  `rs/moq-tokio/src/quic/backend.rs`).
- Text forms refuse it: serde skips the variant (serializing a config holding
  it is an error, not a silent `bbr`), `FromStr` and the `usage_rs` value
  list name only `bbr`, `cubic`, `unlimited`. If `usage_rs::ValueEnum` cannot
  skip a variant, implement its parsing by hand.
- `Debug` prints `Custom(..)`; equality, if kept, compares the factory by
  `Arc::ptr_eq`. Drop `Copy`, and fix callers that relied on it
  (moq-relay's config, moq-ffi's `MoqCongestionControl` mapping, OBS and
  other wrappers only construct named variants).
- Test: a factory counting its `build` calls runs on a real dialed and
  accepted connection, and each text form refuses or skips `Custom`.
- `rs/moq-tokio/MIGRATE.md` notes the lost `Copy`; `doc/` gains a line on the
  Rust-only option next to the existing congestion-control lines.

## Related

- [Realtime uplink congestion control](/quest/m5/quic-realtime.md) - its winners still join as named variants
