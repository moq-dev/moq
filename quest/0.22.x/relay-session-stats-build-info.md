# [S] Expose per-session stats in /sessions and build_info in /metrics

## Goal

Report each live session's transport stats and sample age as an optional `stats` object on `GET /sessions` without holding strong session handles that could keep closed sessions alive, and expose the relay's build version as `build_info` on `GET /metrics`.

Non-goals: adding per-session series to `/metrics` (unbounded cardinality); reporting outbound cluster peer state or reconnect counts (tracked in [moq-dev/moq#11994](https://github.com/moq-dev/moq/issues/11994)); adding node-wide aggregate media or retrieval counters (separate draft PRs [moq-dev/moq#11337](https://github.com/moq-dev/moq/pull/11337) and [moq-dev/moq#11338](https://github.com/moq-dev/moq/pull/11338)); awaiting async per-session refreshes (`Session::sample()`) inside `/sessions`.

## Plan

Decided 2026-12-21 (maintainer, `/quest-import` of [moq-dev/moq#12953](https://github.com/moq-dev/moq/issues/12953)):
- ✅ Expose optional transport `stats` and sample age per live session in `GET /sessions` (using weak handles so closed sessions are never kept alive) and `build_info` in `GET /metrics`; never put per-session series in `/metrics` (rejected: per-session Prometheus labels, which explode cardinality; omitting sample age, because `Session::stats()` samples on demand and an initial read can reflect an older snapshot).

Guidance:

1. **Always store `Weak<moq_net::Session>` on established sessions (`rs/moq-relay/src/session.rs`, `rs/moq-relay/src/session/activity.rs`)**:
   - Currently `Registration::established` (`rs/moq-relay/src/session/activity.rs:299-321`) returns early when `sessions.changes` is `None` (whenever `Relay::activity()` was not called, which is every standalone relay).
   - Transition `entry.phase` to `Phase::Established` (holding `Weak<moq_net::Session>`) unconditionally in `established()`, calling `session.observe(self.key, changes)` and `changes.notify()` only when `sessions.changes` is `Some`. Never store a strong `Arc<Session>` in `Registry`.
2. **Sample on demand outside the registry lock (`rs/moq-relay/src/session.rs`)**:
   - In `Registry::list` (`rs/moq-relay/src/session.rs:163`), collect matching entries' snapshot fields and `Option<Weak<Session>>` under the mutex, release the mutex, then transiently `upgrade()` each `Weak<Session>` to call `session.stats()` (`rs/moq-net/src/session.rs:489`) and immediately drop the `Arc<Session>`.
   - Using synchronous `Session::stats()` costs nothing when `/sessions` is unread, never blocks `/sessions` on slow sessions, and marks `demanded = true` so subsequent reads pick up 100 ms refreshes.
   - Omit `stats` (`None`) for `Phase::Admitted`, `Phase::Closed(_)`, or any session whose `Weak::upgrade()` returns `None`.
3. **JSON shape on `session::View` (`rs/moq-relay/src/session.rs`)**:
   - Add `pub stats: Option<Stats>` (naming the view struct cleanly within `crate::session`) to `#[non_exhaustive] pub struct View` (`rs/moq-relay/src/session.rs:513`), with `#[non_exhaustive]` and `#[serde_with::skip_serializing_none]`.
   - Expose the transport metrics from `moq_net::session::Stats` (`rs/moq-net/src/session.rs:117`): `rtt`, `estimated_send_rate`, `bytes_sent`, `bytes_received`, `bytes_lost`, `packets_sent`, `packets_received`, `packets_lost`, `streams_evicted`, `credit_stalls`, `credit_stalled`, and `datagrams_unrouted`, keeping unavailable fields omitted (`None` means not reported, not zero).
   - Include the sample's age derived from `kio::clock::now().saturating_duration_since(stats.at)` (mirroring `rs/moq-relay/src/nodes.rs:186`'s `seconds_ago` convention for `kio::clock::Instant`, which both tokio and io_uring stamp `Stats.at` with at `rs/moq-net/src/session.rs:885` and `rs/moq-relay/src/uring.rs:710`).
4. **`build_info` on `/metrics` (`rs/moq-relay/src/internal.rs`)**:
   - Export `moq_relay_build_info{version="<CARGO_PKG_VERSION>"} 1` using `env!("CARGO_PKG_VERSION")` (matching `rs/moq-relay/src/auth.rs:32` and `rs/moq-relay/src/config.rs:196`).
   - With `prometheus-client 0.26.0`, verify whether `MetricType::Info` / `prometheus_client::metrics::info::Info` appends `_info` automatically (just as `MetricType::Counter` appends `_total` at `rs/moq-relay/src/internal.rs:556`), passing `"moq_relay_build"` if it does so the emitted series is `moq_relay_build_info`, never `moq_relay_build_info_info`.
5. **Docs and tests (`doc/bin/relay/http.md`, `rs/moq-relay`)**:
   - Document `moq_relay_build_info` under `GET /metrics` and the optional `stats` object (including sample age and on-demand sampling) under `GET /sessions` in `doc/bin/relay/http.md`.
   - Tests:
     - `/sessions` on a standalone relay (without `Relay::activity()` called) returns `stats` and sample age for established live sessions, and omits `stats` for admitted-not-established or closed sessions.
     - Dropping the session's owner frees it even while its `Registration` remains in `Registry` (the registry holds only `Weak<Session>`).
     - `/metrics` includes `moq_relay_build_info{version="..."} 1` as valid OpenMetrics text and emits no per-session series.

Public API: additive `stats` field on `#[non_exhaustive] moq_relay::session::View` and a new `#[non_exhaustive]` stats view struct (`0.22.x` patch-safe). Wire: none.

## Closes

- [#12953](https://github.com/moq-dev/moq/issues/12953)

## Related

- [Add /ready endpoint for relay drain state](/quest/0.22.x/relay-ready-endpoint.md) - also edits `rs/moq-relay/src/internal.rs` and `doc/bin/relay/http.md`
- [Warn on expired TLS certificates and expose cert metrics](/quest/0.22.x/relay-cert-expiry-metrics.md) - also edits `rs/moq-relay/src/internal.rs` and `doc/bin/relay/http.md`
