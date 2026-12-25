# [S] In-process observer for drained stats reports

## Goal

An embedder observes every drained `moq_net::stats::Report` in-process,
including the final shutdown readout, while `moq_stats::Producer` stays the
only `Registry::report()` drainer.

## Plan

Decided 2026-12-24 (maintainer, `/quest-import` of
[#13795](https://github.com/moq-dev/moq/issues/13795)): ✅ synchronous observer
receiving one `#[non_exhaustive]` struct holding the drained `&Report`, the
drain timestamp, and whether it is the final shutdown drain (rejected:
`Fn(&Report, Instant, bool)` tuple callback, returned async handle/feed, or
closing without adding an observer).

Design notes:

- **Timestamp type**: `moq_net::clock::Instant` is a direct re-export of
  `kixel_net::clock::Instant` / `kio::clock::Instant`
  (`rs/moq-net/src/clock.rs:7`, `rs/kixel-net/src/clock.rs:5`), so both names
  refer to the same Rust type. Expose `moq_net::clock::Instant` on the
  `#[non_exhaustive]` observer struct so it matches `moq-stats`'s existing
  public API (`moq_net::stats::Report`, `Registry`, `Path`) without requiring
  embedders to depend directly on `kio`. Pass the drain instant into
  `Drain::collect` so the observer sees the exact `Instant` passed to
  `Registry::report(&mut self.report, now)`.
- **Drain and final-readout semantics**: `Drain::collect`
  (`rs/moq-stats/src/produce.rs`) calls `Registry::report`, which prunes
  unheld closed traffic and session entries (`rs/moq-net/src/stats.rs:1663-1701`),
  and `Running::poll_run` runs the final drain only when `finished` is set via
  `Producer::finish()`. Document explicitly when no final observer readout is
  delivered: dropping the last `Producer` clone without calling
  `Producer::finish()`, calling `Producer::finish()` before the publisher's
  first poll (where `Running::start` returns `None`), origin refusal at start,
  or a `poll_release` failure (`moq-relay` already calls `producer.finish()` on
  drain at `rs/moq-relay/src/cluster.rs:2585`; see the field comment at
  `:2087-2092`).
- **Additive `0.22.x` shape**: `version.json` is `additive`, so add the
  observer as an optional field/setter rather than changing existing
  constructors. Wrap the `Arc<dyn Fn(&DrainReport<'_>) + Send + Sync>` callback
  in a small `Clone + Debug` observer type so both `moq_stats::produce::Config`
  and `moq_relay::stats::Config` (which derives `Debug`) stay `Clone + Debug`
  without breaking existing callers.

Implementation steps:

1. In `rs/moq-stats/src/produce.rs`, add a `#[non_exhaustive]` observer event
   struct carrying `pub report: &'a Report`, `pub at: moq_net::clock::Instant`,
   and `pub is_final: bool` (or equivalent documented fields), plus an optional
   observer field and `with_*` setter on `produce::Config`.
2. In `Drain::collect` and `Running::poll_run` (`rs/moq-stats/src/produce.rs`),
   invoke the observer synchronously with the drained `&self.report`, the drain
   `Instant`, and `is_final = false` on each periodic tick and `is_final = true`
   on the `finished` drain after `Producer::finish()`.
3. In `rs/moq-relay/src/stats.rs`, add the corresponding
   `#[usage(skip)] #[serde(skip)]` observer field on `moq_relay::stats::Config`
   and forward it into `moq_stats::produce::Config` in `Config::build`.
   Preserve and restore the field in `Programmatic`
   (`rs/moq-relay/src/config.rs:472-540`) alongside `stats_registry`.
4. Fail loud on unsupported relay stats modes: `Config::build`
   (`rs/moq-relay/src/stats.rs`) returns no publisher for `Mode::Off` and
   `Mode::Aggregate`, so configuring an observer with `Mode::Off` or
   `Mode::Aggregate` must return an error at setup (`Config::check` and
   `Config::build`), never silently ignore it.
5. Add unit tests in `rs/moq-stats` and `rs/moq-relay` covering periodic
   observations, the final shutdown readout after `Producer::finish()`
   (including entries pruned on that drain), no final readout when the last
   `Producer` drops without `finish()`, `Programmatic` preservation across
   `Config::resolve`, and setup failure when an observer is configured with
   `Mode::Off` or `Mode::Aggregate`.

Public API: additive in `moq-stats` and `moq-relay`. Wire: none.

## Closes

- [#13795](https://github.com/moq-dev/moq/issues/13795)

## Related

- [Move moq_relay::Config programmatic hooks onto a builder and simplify tls::Listen client auth](/quest/0.23/relay-programmatic-builder.md) - moves programmatic relay hooks off `moq_relay::Config` in 0.23
