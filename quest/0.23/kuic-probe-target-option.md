# [XS] Replace kuic set_probe_target 0 sentinel with an optional rate

## Goal

Change `kuic::Connection::set_probe_target` (`rs/kuic/src/connection/forward.rs`) from `u64` (using `0` as "never probe") to `Option<NonZeroU64>` (matching `kongest`'s `Controller::on_probe_target` from [moq-dev/moq#10684](https://github.com/moq-dev/moq/pull/10684)) and update its callers in `moq-tokio` and `moq-uring`.

## Plan

Decided 2026-12-05 (maintainer, `/quest-import` of [#10717](https://github.com/moq-dev/moq/issues/10717)): ✅ defer to `m3` so this minor `kuic` signature cleanup does not gate the `0.22.0` cut (rejected: landing in `m2`).

- Update `kuic::Connection::set_probe_target` and its internal `bandwidth_probe::report_target` plumbing to accept `Option<NonZeroU64>` directly.
- Update the two callers: `rs/moq-tokio/src/quic/driver/connection.rs` and `rs/moq-uring/src/quic/driver/connection.rs`.

## Closes

- [#10717](https://github.com/moq-dev/moq/issues/10717)
