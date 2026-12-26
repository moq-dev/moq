# [M] Export lag/drift histograms and dropped-content counters on /metrics and bound Tier label cardinality

## Goal

Surface the egress viewer ACK-lag histogram, ingress publisher arrival-drift histogram, unacknowledged dropped-content counters, and timestamp-regression counters already collected by `moq-net::stats` on `moq-relay`'s `/metrics`, fix `Registry::snapshot_at()` skipping `frontiers.sample()` in `Storage::Full`, and bound `Tier` label length and distinct-tier cardinality so a misconfigured auth decider cannot cause unbounded RAM growth or Prometheus time-series explosion.

Non-goals: per-broadcast `.stats` path scoping and per-prefix entry caps (owned by [stats-scoped-per-level](/quest/0.23/stats-scoped-per-level.md)), or `moq_relay_ingest_stalls_total` (owned by [relay-stall-failover-and-nodes-observability](/quest/0.22.x/relay-stall-failover-and-nodes-observability.md)).

## Plan

Verified state on `main`:
- **Unbounded `Tier` cardinality trap**:
  - `rs/moq-auth/src/tier.rs:7-18` validates `Grant.tier` only for ASCII character syntax (`/`-joined segments of alphanumerics, `.`, `_`, `-`) with no maximum byte length and no cap on distinct tier values.
  - `rs/moq-net/src/stats.rs:914,1576,1693-1734`: `Tier(Path)` is an arbitrary string; whenever a broadcast or session row is pruned in `Registry::report()`, its totals fold permanently into `shared.retired: Snapshot` keyed by `tier.clone()`, which is never pruned for the relay's lifetime.
  - `rs/moq-relay/src/internal.rs:809-1080` multiplies every distinct `Tier` across ~90 Prometheus time series (`encode_traffic`, `encode_sessions`, `encode_routes`, and `control`). An auth server bug emitting per-broadcast, per-room, or per-user strings into `Grant.tier` grows RAM in `shared.retired` and Prometheus TSDB cardinality without bound.
- **Collected timeliness histograms & dropped counters omitted from `/metrics` (and stale in `Storage::Full`)**:
  - `rs/moq-net/src/stats.rs:647-708` and `rs/moq-net/src/stats/timeliness.rs:58-76` already maintain `Traffic::lag: Histogram` (egress viewer ACK lag in `[50ms, 100ms, 250ms, 500ms, 1s, 2s, 5s, inf]`), `Traffic::drift: Histogram` (ingress arrival drift), `Traffic::dropped: Content` (`bytes`, `frames`, `groups` written but unacknowledged at stream end), and `Traffic::timestamp_regressions: u64`.
  - `rs/moq-net/src/stats.rs:1608-1628`: `Registry::snapshot_at()` calls `total.traffic.frontiers.sample(now)` in `Storage::Aggregate` (`:1609`), but omits `counters.frontiers.sample(now)` in `Storage::Full` (`:1620-1628`), leaving `Snapshot::traffic()`'s `lag` histogram stale between `report()` runs.
  - `rs/moq-relay/src/internal.rs:809-875` (`encode_traffic`) exports `stale_{bytes,frames,groups}` but omits `lag`, `drift`, `dropped`, and `timestamp_regressions`, even though `internal.rs:1363-1402` already implements OpenMetrics `MetricType::Histogram` encoding.

Implementation:
1. **Fix `Storage::Full` frontier sampling (`rs/moq-net/src/stats.rs:1620-1628`)**:
   - Sample `counters.frontiers.sample(now)` only when collecting `Storage::Full` rows in `Registry::snapshot_at()` (opt-in `stats.mode = Mode::Full` scrape/report path, zero work on media writes or when `stats.mode = Mode::Off`, respecting lock ordering with `shard-session-stats-bytes` so snapshots remain cheap and lock-safe), so opt-in `/metrics` reads fresh egress lag even when `report()` runs less frequently than scrapes.
2. **Export timeliness histograms and dropped/regression counters on opt-in `/metrics` (`rs/moq-relay/src/internal.rs`)**:
   - Exported strictly on `moq-relay`'s opt-in `internal` listener (`/metrics`, disabled by default unless `internal.listen` is set), never published to public listeners:
   - Encode `moq_net::stats::Histogram` as OpenMetrics `MetricType::Histogram` (using `Histogram::EDGES` in seconds `[0.05, 0.1, 0.25, 0.5, 1.0, 2.0, 5.0, +Inf]`, byte-weighted cumulative buckets, with a documented bucket-sum/count convention matching OpenMetrics):
     - `moq_relay_egress_lag_bytes` (Histogram, label `tier`, from `Role::Publisher` `Traffic::lag`)
     - `moq_relay_ingress_drift_bytes` (Histogram, label `tier`, from `Role::Subscriber` `Traffic::drift`)
   - Export cumulative counters in `encode_traffic`:
     - `moq_relay_dropped_bytes`, `moq_relay_dropped_frames`, `moq_relay_dropped_groups` (labels `tier`, `role`)
     - `moq_relay_ingress_timestamp_regressions` (label `tier`, from `Role::Subscriber`)
3. **Bound `Tier` length and distinct-tier cardinality (`rs/moq-auth/src/tier.rs`, `rs/moq-net/src/stats.rs`, `rs/moq-stats/src/{lib,produce}.rs`, `js/stats/src/frame.ts`, `rs/moq-relay/src/internal.rs`, `doc/concept/stats.md`)**:
   - Enforce a configurable distinct-tier cap on `moq_net::stats::Config` (default 64, well above real billing/region tier sets) and handle tiers exceeding the 64-byte length bound or the distinct-tier cap per the `## Waiting` choices below without encoding any sentinel string inside `Tier` (per `AGENTS.md`).
   - If the overflow-rollup option is chosen, represent overflow traffic and session totals explicitly on both `Snapshot` (for `/metrics`) and `#[non_exhaustive] Report` (`rs/moq-net/src/stats.rs:1164,1197`), publishing only aggregate `Totals` with zero raw overflow tier strings, paths, or session identities. Because `TotalsFrame` (`rs/moq-stats/src/lib.rs:80`, `js/stats/src/frame.ts:164`) is `BTreeMap<String, Totals>` keyed directly by tier label, leave `totals.json`, `PresenceFrame`, `PrefixFrame`, and per-tier bucket frames unchanged (per-tier presence, prefix, and bucket frames omit overflow rows), publish overflow totals on a separate dedicated `.stats` track (`overflow.json`, only when opt-in `stats.mode = Mode::Full` is enabled and omitted when zero) carrying a typed `Totals` frame with its own additive reader in `moq-stats` and `@moq/stats`, and document `overflow.json` alongside `totals.json` in `doc/concept/stats.md`.

Verification:
- Unit and integration tests in `rs/moq-auth`, `rs/moq-net`, `rs/moq-stats`, `js/stats`, and `rs/moq-relay`:
  - `Registry::snapshot()` in `Storage::Full` reflects live `lag` without requiring an intervening `report()` call.
  - `/metrics` exposition parses cleanly as OpenMetrics text and emits `moq_relay_egress_lag_bytes`, `moq_relay_ingress_drift_bytes`, `moq_relay_dropped_{bytes,frames,groups}_total`, and `moq_relay_ingress_timestamp_regressions_total`.
  - Admitting more than `max_tiers` distinct tiers or oversized tiers keeps `/metrics` series count and `shared.retired` strictly bounded while keeping both `/metrics` and `moq-stats` (`totals.json` + `overflow.json`) totals exact without colliding with a real tier named `"overflow"` (or rejecting per the settled choices).
- Run `quest gate cargo test -p moq-auth -p moq-net -p moq-stats -p moq-relay`, `quest gate just js test`, and `quest gate just api-diff --deny`.

Public API: additive (optional `max_tiers` setter on `moq_net::stats::Config`, typed overflow readout on `Snapshot` and `Report` plus an additive `overflow.json` track/reader in `moq-stats` and `@moq/stats` leaving `TotalsFrame` unchanged if overflow-rollup is chosen, new OpenMetrics families on `/metrics`). Wire: additive optional `overflow.json` track on `.stats` broadcasts if overflow-rollup is chosen (`totals.json`, presence, prefix, and bucket frames stay unchanged and omit overflow rows), else none.

## Waiting

- Maintainer: How should `moq_net::stats::Registry` and `moq-stats` handle grants naming a new `tier` once the distinct-tier cap (default 64) is reached?
  - Fold overflow tiers into a separate typed overflow bucket on `Snapshot` (`/metrics`) and `Report`, published on a separate dedicated `.stats` track (`overflow.json` carrying `Totals`, leaving `totals.json` and per-tier presence/prefix/bucket frames unchanged and omitting overflow rows from them) alongside `moq_relay_stats_tier_overflow_total` (Recommended) - keeps sessions admitted and both `/metrics` and `.stats` totals exact while strictly bounding Prometheus series cardinality and avoiding sentinel strings inside `Tier` or `TotalsFrame`
  - Refuse grants naming a new tier once the distinct-tier cap is reached - fails loud at admission with no `Report` or `.stats` track additions, but an auth-server tier misconfiguration breaks live sessions instead of degrading metrics grouping
- Maintainer: How should `0.22.x` handle `Grant.tier` values longer than 64 bytes (which `Grant::validate` currently accepts)?
  - Fold tiers over 64 bytes into the overflow bucket during `0.22.x` and defer rejecting them in `Grant::validate` to `0.23` (Recommended) - bounds `/metrics` label size immediately without breaking an existing auth server in a patch release
  - Reject tiers over 64 bytes directly in `moq_auth::tier::validate` in `0.22.x` - enforces the limit at the boundary immediately, but could refuse sessions if an existing auth server emits longer tiers

## Related

- [Expose cache-eviction, route-failover, preemption, and /nodes error telemetry](/quest/0.22.x/relay-stall-failover-and-nodes-observability.md) - owns `moq_relay_ingest_stalls_total` and cache-eviction/route-switch/preemption counters
- [Release outer sessions lock during stats snapshots and adaptively shard SessionCounters::bytes](/quest/0.22.x/shard-session-stats-bytes.md) - touches `Registry::snapshot_at()` lock structure
- [Scope opt-in .stats per path level and bound Registry path cardinality](/quest/0.23/stats-scoped-per-level.md) - bounds per-broadcast path cardinality for `.stats` in `0.23`
