# [M] Expose cache-eviction, route-failover, preemption, and /nodes error telemetry

## Goal

Give `moq.pro` and relay operators <60-second visibility into cache eviction causes, standby/rival route failovers, stream-credit preemptions, ingest stalls, peer disconnect causes on `/nodes`, and track/group correlation in `moq-net` logs without regressing fanout hot-path cost.

## Plan

Verified state on `main`:
- `rs/moq-relay/src/internal.rs:678-695,980-995` exports instantaneous cache byte gauges (`used`, `pinned`, `capacity`) and transport `credit_stalls`/`cwnd_blocked_us`, but does not export cumulative cache evictions by reason, route failover switches, stream-credit preemptions, aggregate ingest stalls, or a `peers_down` gauge.
- `rs/moq-relay/src/nodes.rs:180-226` exposes `last_connected`, `last_disconnected`, and `reconnects` on `/nodes`, omitting the peer's last disconnect error/reason (while `moq.pro/rs/health/src/mesh.rs:31` ignores unknown JSON fields, making new optional fields drop-in compatible).
- Only connection-level `info_span!` definitions exist in `rs/moq-relay` (`connection.rs:294`, `cluster/remote.rs:295`, `cluster/beside.rs:32`); `rs/moq-net/src/lite/*` and `model/resume/*` carry no structured `broadcast` / `track` / `subscribe_id` / `group` fields on track/group/failover transitions, making single-track stalls inside multiplexed cluster links hard to trace.

Implementation:
- **Relay `/metrics` stall & failover telemetry (`rs/moq-relay/src/internal.rs`, `rs/moq-net/src/stats/`)**:
  - Export Prometheus counters:
    - `moq_relay_cache_evictions_total{reason}` (`budget`, `live_edges`, `max_age`, `idle`)
    - `moq_relay_route_switches_total{reason}` (failover/standby/rival promotion vs drain)
    - `moq_relay_stream_preemptions_total` (lowest-`sendOrder` open stream resets under `MAX_STREAMS` exhaustion)
    - `moq_relay_ingest_stalls_total` (aggregated from `moq-net`'s existing timeliness stall tracking)
  - Export Prometheus gauge `moq_relay_peers_down` reflecting dialed cluster peers currently disconnected.
- **`/nodes` peer failure reason (`rs/moq-relay/src/nodes.rs`, `rs/moq-relay/src/cluster/remote.rs`)**:
  - Record and serialize optional `last_error: Option<String>` (omitted when `None` or cleared on clean reconnect/established session) on `/nodes` peer snapshots so operators immediately see why a cluster link dropped without hunting journal logs.
- **Control-plane structured tracing in `moq-net` (`rs/moq-net/src/lite/{publisher,subscriber}`, `model/resume`)**:
  - Attach `debug_span!` / structured fields (`broadcast`, `track`, `subscribe_id`, `group`, `route`) on control-plane lifecycle events (subscribe open/end, route switch/failover, stream preemption, group open/abort). Never add spans or string formatting on the per-frame hot path.

Verification:
- Unit and integration tests in `rs/moq-relay` (`internal/tests.rs`, `nodes.rs` tests) verifying each new Prometheus metric increments on its triggering condition (cache eviction by reason, route switch, stream preemption, peer disconnect) and `/nodes` includes `last_error` after a peer failure and clears/updates it on reconnect.
- Run `quest gate cargo test -p moq-net -p moq-relay` and check `just bench-fanout` (or confirm zero per-frame span overhead).

Public API: additive (new Prometheus metrics on `/metrics` and optional `last_error` field on `/nodes` JSON). Wire: none.
