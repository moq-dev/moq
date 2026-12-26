# [S] Export lag/drift histograms and dropped-content counters on /metrics and bound Tier cardinality

## Goal

Fix `Registry::snapshot_at()` skipping `frontiers.sample()` in `Storage::Full`, surface the egress viewer ACK-lag histogram, ingress publisher arrival-drift histogram, dropped-content counters, and timestamp-regression counters already collected by `moq-net::stats` on `moq-relay`'s `/metrics`, and bound `Tier` byte length (`64` bytes) and distinct-tier cardinality (`64` tiers by default) by failing loud at validation and admission so a misconfigured auth decider cannot cause unbounded RAM growth or Prometheus time-series explosion.

Non-goals: adding an `overflow.json` `.stats` wire track or overflow readers in `moq-stats`/`@moq/stats` (rejected in favor of failing loud at admission with zero new wire/stats surface), per-broadcast `.stats` path scoping (owned by [stats-scoped-per-level](/quest/0.23/stats-scoped-per-level.md)), or `moq_relay_ingest_stalls_total` (owned by [relay-stall-failover-and-nodes-observability](/quest/0.22.x/relay-stall-failover-and-nodes-observability.md)).

## Plan

Decided 2026-12-26:
- Enforce `MAX_TIER_BYTES = 64` directly in `moq_auth::tier::validate` (returning `Error::InvalidTier`), enforcing the length bound where `Grant.tier` is created rather than deferring to `0.23`.
- Cap distinct tiers in `moq_net::stats::Registry` (`Storage::Full`, default `max_tiers = 64` configurable on `moq_net::stats::Config`) and refuse grants naming a new tier once the cap is reached (fail loud at admission with a rate-limited warning; avoids adding an `overflow.json` `.stats` track, `@moq/stats` wire changes, or sentinel strings).

Verified state on `main`:
- **Unbounded `Tier` cardinality trap**:
  - `rs/moq-auth/src/tier.rs:7-18` validates `Grant.tier` only for ASCII character syntax (`/`-joined segments of alphanumerics, `.`, `_`, `-`) with no maximum byte length and no cap on distinct tier values.
  - `rs/moq-net/src/stats.rs:948,1576,1693-1734`: `Tier(Path)` is an arbitrary string; whenever a broadcast or session row is pruned in `Registry::report()`, its totals fold permanently into `shared.retired: Snapshot` keyed by `tier.clone()`, which is never pruned for the relay's lifetime.
  - `rs/moq-relay/src/internal.rs:809-1080` multiplies every distinct `Tier` across ~90 Prometheus time series (`encode_traffic`, `encode_sessions`, `encode_routes`, and `control`). An auth server bug emitting per-broadcast, per-room, or per-user strings into `Grant.tier` grows RAM in `shared.retired` and Prometheus TSDB cardinality without bound.
- **Collected timeliness histograms and dropped counters omitted from `/metrics` (and stale in `Storage::Full`)**:
  - `rs/moq-net/src/stats.rs:647-708` and `rs/moq-net/src/stats/timeliness.rs:58-76` already maintain `Traffic::lag: Histogram` (egress viewer ACK lag in `[50ms, 100ms, 250ms, 500ms, 1s, 2s, 5s, inf]`), `Traffic::drift: Histogram` (ingress arrival drift), `Traffic::dropped: Content` (`bytes`, `frames`, `groups` written but unacknowledged at stream end), and `Traffic::timestamp_regressions: u64`.
  - `rs/moq-net/src/stats.rs:1608-1628`: `Registry::snapshot_at()` calls `total.traffic.frontiers.sample(now)` in `Storage::Aggregate` (`:1609`), but omits `counters.frontiers.sample(now)` in `Storage::Full` (`:1620-1628`), leaving `Snapshot::traffic()`'s `lag` histogram stale between `report()` runs.
  - `rs/moq-relay/src/internal.rs:809-875` (`encode_traffic`) exports `stale_{bytes,frames,groups}` but omits `lag`, `drift`, `dropped`, and `timestamp_regressions`, even though `internal.rs:1363-1402` already implements OpenMetrics `MetricType::Histogram` encoding.

Implementation:
1. **Fix `Storage::Full` frontier sampling (`rs/moq-net/src/stats.rs:1620-1628`)**:
   - Call `counters.frontiers.sample(now)` when collecting `Storage::Full` rows in `Registry::snapshot_at()` (zero work on media writes or when `stats.mode = Mode::Off`), so opt-in `/metrics` reads fresh egress lag without waiting for `report()`.
2. **Export timeliness histograms and dropped/regression counters on opt-in `/metrics` (`rs/moq-relay/src/internal.rs`)**:
   - Exported strictly on `moq-relay`'s opt-in `internal` listener (`/metrics`, disabled unless `internal.listen` is configured), never published to public listeners:
   - Encode `moq_net::stats::Histogram` as OpenMetrics `MetricType::Histogram` (using `Histogram::EDGES` in seconds `[0.05, 0.1, 0.25, 0.5, 1.0, 2.0, 5.0, +Inf]`, byte-weighted cumulative buckets, with a documented bucket-sum/count convention matching OpenMetrics):
     - `moq_relay_egress_lag_bytes` (Histogram, label `tier`, from `Role::Publisher` `Traffic::lag`)
     - `moq_relay_ingress_drift_bytes` (Histogram, label `tier`, from `Role::Subscriber` `Traffic::drift`)
   - Export cumulative counters in `encode_traffic`:
     - `moq_relay_dropped_bytes`, `moq_relay_dropped_frames`, `moq_relay_dropped_groups` (labels `tier`, `role`)
     - `moq_relay_ingress_timestamp_regressions` (label `tier`, from `Role::Subscriber`)
3. **Bound `Tier` length and distinct-tier cardinality (`rs/moq-auth/src/tier.rs`, `rs/moq-net/src/stats.rs`, `rs/moq-relay/src/auth.rs`, `rs/moq-relay/src/auth/refresh.rs`, `rs/moq-relay/src/refusals.rs`)**:
   - In `rs/moq-auth/src/tier.rs:7-18`, reject tiers exceeding `MAX_TIER_BYTES = 64` with `Error::InvalidTier` (and mirror the 64-byte bound in `js/auth` `TierSchema` / `GrantSchema` per Cross-Package Sync).
   - Add a configurable `max_tiers` limit on `moq_net::stats::Config` (default `64`, well above real billing/region tier sets) and a fallible `Registry::try_tier(&self, tier: Tier) -> Option<Handle>` that tracks admitted distinct tiers in `Storage::Full` (always permitting already-tracked tiers and `Tier::default()`) and returns `None` once `max_tiers` distinct non-default tiers have been admitted. Have infallible `Registry::tier` fall back to `Tier::default()` for any unadmitted tier once the cap is full so no internal caller can ever create rows past `max_tiers`.
   - Cover all three relay entry paths into `Registry`:
     - **Admission** (`rs/moq-relay/src/auth.rs`): check `try_tier` before admitting a grant's tier; when the cap is reached, refuse the session with a clear refusal reason and a rate-limited `warn!`.
     - **Revalidation / retag** (`rs/moq-relay/src/auth.rs:764`, `rs/moq-relay/src/auth/refresh.rs:761`): check `try_tier` before retagging a live session to a new tier; if the new tier would exceed `max_tiers`, fail loud and end the session (matching admission refusal) rather than inserting an unbounded tier row.
     - **Refusals** (`rs/moq-relay/src/refusals.rs:80-87`): record refusals carrying an unadmitted (or cap-rejected) tier under `Tier::default()` (`""`) instead of inserting a new tier into `shared.sessions` / `shared.retired`, so refused sessions can never grow tier cardinality.

Verification:
- Unit and integration tests in `rs/moq-auth`, `js/auth`, `rs/moq-net`, and `rs/moq-relay`:
  - `moq_auth::tier::validate` and `@moq/auth` reject tiers > 64 bytes and accept 64-byte tiers.
  - `Registry::snapshot()` in `Storage::Full` reflects live `lag` without requiring an intervening `report()` call.
  - `/metrics` exposition parses cleanly as OpenMetrics text and emits `moq_relay_egress_lag_bytes`, `moq_relay_ingress_drift_bytes`, `moq_relay_dropped_{bytes,frames,groups}_total`, and `moq_relay_ingress_timestamp_regressions_total`.
  - Admitting more than `max_tiers` distinct tiers refuses new unseen tiers cleanly on both initial admission and revalidation/retag, records refusals naming unadmitted tiers under `Tier::default()`, continues admitting existing tiers, and keeps `shared.retired` and `/metrics` series strictly bounded.
- Run `quest gate cargo test -p moq-auth -p moq-net -p moq-relay`, `quest gate just js test`, and `quest gate just api-diff --deny`.

Public API: additive (`max_tiers` on `moq_net::stats::Config`, `Registry::try_tier`, new OpenMetrics families on `/metrics`; enforces 64-byte tier cap in `moq-auth` and `@moq/auth`). Wire: none.

## Related

- [Expose cache-eviction, route-failover, preemption, and /nodes error telemetry](/quest/0.22.x/relay-stall-failover-and-nodes-observability.md) - owns `moq_relay_ingest_stalls_total` and cache-eviction/route-switch/preemption counters
- [Scope opt-in .stats per path level and bound Registry path cardinality](/quest/0.23/stats-scoped-per-level.md) - bounds per-broadcast path cardinality for `.stats` in `0.23`
