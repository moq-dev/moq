# [S] Decouple kuic local max_streams cap from peer-advertised max_streams

## Goal

Allow `kuic::Limits` (and `moq-tokio` / `moq-relay` QUIC configuration) to bound locally opened concurrent streams independently of the peer stream cap advertised via `max_streams`, via an additive optional `max_local_streams` setting that falls back to `max_streams` when unset.

Non-goals: breaking existing `kuic::Limits`, `moq_tokio::quic::Config`, or `moq-relay` config defaults (`just api-diff --deny` must pass in `0.23.x` `phase = "additive"`), or removing local outbound stream bounding.

## Plan

Decided 2026-12-30 (maintainer, `/quest-plan` 24h repository audit of [#14976](https://github.com/moq-dev/moq/issues/14976)): ✅ triage `#14976` as a `[S]` additive quest in `0.23.x` so operators can lower a client's inbound `max_streams` cap without starving the relay's own outbound `GROUP` streams.

Steps:

1. **`rs/kuic` (`rs/kuic/src/limits.rs`):**
   - Add `pub max_local_streams: Option<NonZeroU64>` (default `None`) to `kuic::Limits` (check `#[non_exhaustive]` / struct-literal impact so `just api-diff --deny` passes; if `Limits` has public fields without `#[non_exhaustive]`, expose via builder/setter or keep field-compatible according to `api-diff`).
   - Use `max_local_streams.or(max_streams)` to cap streams this endpoint opens while continuing to advertise `max_streams` to the peer for peer-opened streams.
2. **`rs/moq-tokio` (`rs/moq-tokio/src/quic.rs`) and `rs/moq-relay` (`rs/moq-relay/src/limits.rs`):**
   - Wire optional `max_local_streams` through `moq_tokio::quic::Config` and `moq-relay` limits/config (preserving existing defaults when unset).
   - Update `doc/bin/relay/config.md`, `rs/kuic`, `rs/moq-tokio`, and `rs/moq-ffi` docs to explain both limits clearly.
3. **Tests & verification:**
   - Add characterization tests in `rs/kuic/src/tests/characterize/limits.rs` verifying that lowering `max_streams` (e.g., peer cap = 2) with a higher `max_local_streams` (e.g., local cap = 16) enforces 2 on peer opens while allowing this side to open >2 streams (up to peer's advertised limit and `max_local_streams`), and that `max_local_streams = None` preserves exact existing behavior.
   - Run `just api-diff --deny`, `just check`, and `just ci`.

Public API: additive (`max_local_streams` option on `kuic`, `moq-tokio`, and `moq-relay` config). Wire: none.

## Closes

- [#14976](https://github.com/moq-dev/moq/issues/14976)
