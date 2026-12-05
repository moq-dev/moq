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
too much), and no new moq-uring API: its config already takes a factory
(`rs/moq-uring/src/quic/transport.rs`), so the relay's io_uring runtime
carries `Custom` through unchanged. An outside controller gets the same
per-packet inputs as the built-in ones once
[public delivery metrics](/quest/m2/kongest-delivery-metrics.md) land, so a
delivery-rate (BBR-family) controller can be built. Two limits stay for now
and are documented on the variant: moq-tokio never enables peer receive
timestamps, so a custom
controller sees `kongest::Acked::received` as `None` (the
[realtime bake-off](/quest/m5/quic-realtime.md) owns turning them on), and the
probe hooks `Controller::paces_probe` and `on_probe_target` stay behind
kongest's `lab` feature, so a custom controller can't size native probes.

## Plan

Decided 2026-12-04 (maintainer, `/quest-plan`):

- ✅ Restore an application-supplied controller for Rust users of moq-tokio
  (rejected: upstreaming every controller as a named variant, keeping
  [moq-dev/moq#8944](https://github.com/moq-dev/moq/pull/8944)'s rule;
  binding callbacks; dropping it). #8944 deleted
  `quic::Config::controller` from
  [moq-dev/moq#7467](https://github.com/moq-dev/moq/pull/7467) because it
  published `kongest::Controller` as a plugin interface while that trait was
  still moving and nothing used it. kongest now publishes it at 0.1, its
  per-packet inputs settle in
  [kongest-delivery-metrics](/quest/m2/kongest-delivery-metrics.md) before
  `Custom` ships, and kuic's `transport::Config::congestion` already takes any
  factory; a downstream user now vendors moq-tokio to run their own.
- ✅ No kuic in moq-tokio's API for this (rejected: accepting a whole
  `kuic::transport::Config`, which couples moq-tokio to every kuic knob).
  `kongest` becomes a public dependency of moq-tokio.
- ✅ A variant of `CongestionControl`, so one field says which controller
  runs (rejected: a `Client`/`Server` builder method, or the old
  `quic::Config::controller` field beside `congestion_control`; either leaves
  two sources that must refuse each other when both are set). Breaking, since
  the enum loses `Copy` and its derived `Eq`/`Hash`, so it lands before the
  `0.22.0` cut.
- ✅ Publish `Custom` only after kongest hands every controller public raw
  delivery metrics ([kongest-delivery-metrics](/quest/m2/kongest-delivery-metrics.md))
  (rejected: shipping `Custom` with a documented "no per-packet state" limit,
  which leaves outside controllers unable to sample delivery rate, since
  `kongest::Packet`'s fields are `pub(crate)` and its sampler is private).

Guidance for the PR:

- The variant is `Custom(Arc<dyn kongest::Factory + Send + Sync>)`; the
  enum's "a new algorithm joins as a variant named after it" stays true for
  algorithms moq-tokio ships. `Resolved::congestion_control` carries it to
  every runtime through the existing `From<CongestionControl>` for the
  factory.
- kongest re-exports `kio::clock::Instant` (`pub use`), since `Controller`'s
  methods and event structs name it: an application depending only on
  `kongest` must be able to implement the trait without matching kio's
  version by hand.
- Text forms refuse it: serde skips the variant (serializing a config holding
  it is an error, not a silent `bbr`), `FromStr` and the `usage_rs` value
  list name only `bbr`, `cubic`, `unlimited`. If `usage_rs::ValueEnum` cannot
  skip a variant, implement its parsing by hand.
- Only `Copy` goes. `Debug`, `PartialEq`, `Eq`, and `Hash` are written by
  hand, comparing and hashing `Custom` by its `Arc`'s pointer, because
  moq-ffi's `MoqCongestionControl` derives them over the enum and exports
  them to every binding (`rs/moq-ffi/src/session.rs`, `uniffi::export(Debug,
  Eq, Hash)`), so bindings keep `Hashable`/`hashCode`/`__hash__`. Fix the
  callers that move it out of a borrow, each now cloning:
  `Config::resolve` (`self.congestion_control.unwrap_or_default()` in
  `rs/moq-tokio/src/quic.rs`), the `congestion_control_parses_by_algorithm_name`
  test in the same file (it reuses `algorithm`), the `transport.congestion`
  line in `rs/moq-tokio/src/quic/backend.rs` and in
  `rs/moq-relay/src/uring.rs`, and moq-ffi's `MoqQuicConfig` conversion in
  `rs/moq-ffi/src/session.rs` (`.map(|algorithm| algorithm.0)` out of an
  `Arc`). Callers that take the enum by value or compare it by reference
  (backend.rs's test `build` closure, moq-relay's config tests) need nothing.
- Test: a factory counting its `build` calls runs on a real dialed and
  accepted connection, and each text form refuses or skips `Custom`.
- The PR's Impact section carries the breaking note (the lost `Copy`), which
  the release cut writes into `MIGRATE.md`. `doc/` gains a line on the
  Rust-only option next to the existing congestion-control lines, and
  `rs/kongest/README.md` says applications may implement `Factory` and
  install it as `Custom`, beside picking a named algorithm.

## Required

- [Public delivery metrics](/quest/m2/kongest-delivery-metrics.md) - outside controllers need the same per-packet inputs as built-in ones

## Related

- [Realtime uplink congestion control](/quest/m5/quic-realtime.md) - its winners still join as named variants
