# [M] Export auth webhook latency, cache fill hit/miss, and QUIC handshake/RTT histograms on /metrics

## Goal

Give relay operators immediate Prometheus `/metrics` visibility into the four remaining latency and backpressure blind spots during 3 AM outages: external auth-server webhook latency and error outcomes, group-cache hit/miss rates and upstream fill latency, QUIC handshake latency and failure outcomes, active-session RTT distribution, and dropped `qlog` trace bytes.

Non-goals: publishing process/runtime histograms onto `.stats` MoQ broadcasts or public endpoints (all metrics here stay strictly on the opt-in `internal` listener `/metrics` with static enum labels and no sensitive URLs, tokens, paths, or error bodies), duplicating cache eviction, route failover, stream preemption, ingest stall, or peer-down metrics owned by [relay-stall-failover-and-nodes-observability](/quest/0.22.x/relay-stall-failover-and-nodes-observability.md), or typed session-failure and drain-forced counters owned by [relay-session-failure-and-drain-metrics](/quest/0.22.x/relay-session-failure-and-drain-metrics.md).

## Plan

Verified state on `main`:
- **Auth decider blind spot (`rs/moq-auth/src/client.rs:377-425`, `rs/moq-relay/src/auth.rs`)**: `Http::request` and `Http::end` issue `connect`, `attach`, `revalidate`, and `end` HTTP POSTs with zero latency timing, zero HTTP outcome classification (`ok`, `refused`, `unavailable`, `timeout`, `invalid_grant`), and zero in-flight gauge. When an external auth server slows down or returns 5xx, operators only see coarse `moq_relay_sessions_refused_total{reason="unavailable"}` with no latency histogram or breakdown by event type.
- **Cache hit/miss & fill latency blind spot (`rs/moq-net/src/model/track/`, `rs/moq-relay/src/internal.rs:678-695`)**: `/metrics` reports only `cache_used_bytes`, `cache_pinned_bytes`, and `cache_capacity_bytes`, with no hit-vs-miss counters or upstream fill latency histogram to show whether viewers are served from warm cache or stalling on cold upstream fills.
- **QUIC handshake, RTT distribution, and `qlog` drop blind spots (`rs/moq-tokio`, `rs/moq-uring`, `rs/moq-relay/src/internal.rs`)**:
  - RTT is only readable per session via `GET /sessions` JSON; `/metrics` has no aggregate active-session RTT distribution.
  - QUIC handshake backlog drops, retries, timeouts, and establishment durations are only logged at `debug` (`rs/moq-tokio/src/quic/backend.rs:972-976`, `rs/moq-uring/src/quic/driver/endpoint.rs:451-522`).
  - `rs/moq-uring/src/quic/qlog.rs:208` drops trace chunks silently past `MEMORY_MAX` (64 MiB) after logging one warning, exposing no Prometheus counter.

Implementation:
All metrics below live strictly on `moq-relay`'s opt-in `internal` listener (`/metrics`, disabled unless `internal.listen` is configured), never on `.stats` broadcasts, use only bounded static enum labels (never URLs, tokens, broadcast paths, peer IPs, or raw auth error bodies), and avoid hot-path allocations or locks:
1. **Auth decider metrics (`rs/moq-auth/src/client.rs`, `rs/moq-relay/src/auth.rs`, `rs/moq-relay/src/internal.rs`)**:
   - Add an additive lightweight atomic metrics collector (fixed exponential latency buckets in seconds, e.g. `5ms..10s`, plus outcome counters and an in-flight gauge, using `kio::clock::Instant` so manual-clock tests are deterministic) wired into `moq-relay::auth` and `Internal`.
   - Export on `/metrics` (only when an external/HTTP auth decider is configured, avoiding permanently-zero series on static-public relays):
     - `moq_relay_auth_requests` (`_total`, labels `event` = `connect|attach|revalidate|end`, `outcome` = `ok|refused|unavailable|timeout|invalid_grant`)
     - `moq_relay_auth_request_duration_seconds` (Histogram, label `event`)
     - `moq_relay_auth_inflight` (Gauge)
2. **Cache hit/miss & upstream fill metrics (`rs/moq-net/src/model/track/`, `rs/moq-relay/src/internal.rs`)**:
   - Count cache hits (group served from held cache without opening an upstream fill) vs misses (upstream fill/flight opened) and observe fill latency (fill request to first frame received) using atomic bucket counters on `moq_net::cache::Pool` (or a sibling stats struct attached to the pool/origin).
   - Export on `/metrics`:
     - `moq_relay_cache_lookups` (`_total`, label `result` = `hit|miss`)
     - `moq_relay_cache_fill_duration_seconds` (Histogram)
3. **QUIC handshake, active-session RTT, and `qlog` drop metrics (`rs/moq-tokio`, `rs/moq-uring`, `rs/moq-relay/src/internal.rs`)**:
   - Record QUIC handshake outcomes (`established`, `timeout`, `backlog_dropped`, `retry`, `failed`) and handshake duration (first packet / accept to established) in `moq-tokio` and `moq-uring` endpoint metrics, exporting `moq_relay_quic_handshakes` (`_total`, label `outcome`) and `moq_relay_quic_handshake_duration_seconds` (Histogram).
   - On `/metrics` scrape, sample latest `rtt` from active sessions in `crate::session::Registry` (zero hot-path cost) into a bounded OpenMetrics gauge histogram / bucket gauge or cumulative-free snapshot (`moq_relay_session_rtt_seconds`, bounded buckets `5ms..2s,+Inf`, following OpenMetrics semantics cleanly).
   - Track dropped `qlog` bytes/events in `rs/moq-uring/src/quic/qlog.rs` (and `moq-tokio` once unified) and export `moq_relay_qlog_dropped_bytes` (`_total`) whenever `quic.qlog` is enabled.

Verification:
- Unit and integration tests in `rs/moq-relay` (`internal/tests.rs`) and `rs/moq-net` using `kio::clock::Manual`:
  - Auth server 200, 403, 503, and timeout responses increment `moq_relay_auth_requests_total` and populate `moq_relay_auth_request_duration_seconds` buckets deterministically, with `moq_relay_auth_inflight` returning to 0.
  - Warm vs cold group subscriptions increment `moq_relay_cache_lookups_total{result="hit"|"miss"}` and record fill duration.
  - QUIC handshake establishment/timeout/backlog-drop and active session RTT appear on `/metrics` as valid OpenMetrics text.
  - Exhausting `qlog` staging budget increments `moq_relay_qlog_dropped_bytes_total`.
- Run `quest gate cargo test -p moq-auth -p moq-net -p moq-tokio -p moq-uring -p moq-relay` and `quest gate just api-diff --deny`.

Public API: additive (new OpenMetrics series on `moq-relay` `/metrics`; additive optional metrics accessors on `moq-auth`, `moq-net::cache::Pool`, `moq-tokio`, and `moq-uring`). Wire: none.

## Related

- [Expose cache-eviction, route-failover, preemption, and /nodes error telemetry](/quest/0.22.x/relay-stall-failover-and-nodes-observability.md) - complementary cache-eviction and failover counters on `/metrics`
- [Export lag/drift histograms and dropped-content counters on /metrics and bound Tier label cardinality](/quest/0.22.x/relay-timeliness-histograms-and-tier-cardinality.md) - exports `lag` and `drift` media-timeliness histograms on `/metrics`
- [Enrich kuic qlog events and add bounded in-memory flight-recorder dump on moq-relay](/quest/0.22.x/kuic-qlog-events-and-flight-recorder.md) - unifies Tokio and io_uring bounded `qlog` sinks
