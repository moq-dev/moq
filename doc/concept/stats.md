---
title: Stats
description: Media quality reports and relay traffic counters published over MoQ
---

# Stats

MoQ publishes operational telemetry over MoQ itself, with no separate polling pipeline required:

1. **Media reports**: optional per-broadcast publisher stats and viewer feedback (`echo`) advertised in the `hang` catalog.
2. **Relay stats**: traffic, viewer, and session counters published by `moq-relay` under `.stats/` (and scraped via Prometheus at [`/metrics`](/bin/relay/http#get-metrics)).

## Media reports

A publisher can advertise a stats track (`stats: { track }`) and solicit viewer feedback (`echo: { path }`) in its `hang` catalog. Both use shared JSON snapshot schemas (`hang::{stats, echo}::Snapshot` in Rust, `Hang.{Stats, Echo}.SnapshotSchema` in `@moq/hang`) mapping catalog rendition IDs to cumulative counters plus optional transport metrics (RTT, loss, bitrate estimate).

- **CLI**: `moq import --report` and `--echo-path <path>`; `moq export --echo <name>` or `moq play --echo <name>`; read them with `moq export report`, `moq export health`, and `moq export echo`. See [Reports and feedback](/bin/cli#reports-and-feedback).
- **Browser**: `<moq-publish stats echo-path="...">` and `<moq-watch echo="...">`.

`.echo` feedback broadcasts are deprecated: 0.23.0 replaces them with `feedback` over `LISTEN`/`PUBLISH`. Publisher stats and health grading stay.

### MPEG-TS sections

MPEG-TS imports add an `mpegts` section with per-PID access-unit counts, quiet times, and ETSI TR 101 290 error counters (`tsSyncLoss`, `continuityCountError`, `pcrRepetitionError`, etc.). TS exports add a `release` section tracking dropped/trimmed frames, source gaps, deadline margin, and clock drift. See `moq_mux::container::ts::stats::Report` for exact field definitions.

### Health

`hang::health` (Rust) and `Hang.Health` (JS) grade two consecutive publisher or viewer snapshots into `unknown`, `healthy`, `degraded`, or `unhealthy` with per-signal evidence:

| Input | Role | Degraded | Unhealthy |
| --- | --- | --- | --- |
| `rtt` | both | 300 ms | 800 ms |
| `loss` | publisher | 2% | 10% |
| `headroom` | publisher | `< 1.5x` | `< 1.0x` |
| `skipped` | publisher | 1% | 5% |
| `late` | viewer | 1% | 5% |
| `errors` | viewer | 1% | 5% |
| `stalled` | viewer | 1% | 5% |

All thresholds and the 5-second staleness window are configurable.

## Relay broadcasts

In [full stats mode](/bin/relay/config#stats), each relay publishes a hidden broadcast at `<prefix>/node/<node>` (default `.stats/node/<node>`). Use [`moq-stats`](https://docs.rs/moq-stats) (Rust) to read it, or [`moq fetch`](/bin/inspect#stats) to look at the raw frames: it does not apply the merge patches. Aggregate mode exposes node totals on [`/metrics`](/bin/relay/http#get-metrics) only.

### Root broadcasts

With `stats.roots = true`, each authorization root also receives its own isolated stats broadcast at `<root>/<prefix>/node/<node>`, readable with a grant scoped to that root alone.

### Bucket tracks

Counters are split by **tier** (from the auth grant or `--cluster-tier`) and grouped into buckets by the first `stats.depth` path segments:

| Track | Contents |
| --- | --- |
| `totals.json` | Cumulative node-wide totals per tier (use this for billing). |
| `[<bucket>/]bucket.<epoch>.json` | Per-path traffic and per-label session presence within one bucket; discovered via `TRACKS` (`moq-lite-07`). |
| `[<label>/]presence.json` | On-demand session presence for one stats label. |
| `[<label>/]outcomes.json` | On-demand refusal and abnormal-close events for one stats label. Node broadcast only, not root broadcasts. |
| `[<path>/]prefix.json` | On-demand traffic rollup for a broadcast prefix and its children. |

### Traffic

Each `publisher` (egress) and `subscriber` (ingress) entry reports cumulative counters: `bytes`, `frames`, `groups`, `datagrams`, `announces_started`/`ended`, `broadcasts_started`/`ended` (live viewers = started minus ended), `subscriptions_started`/`ended`, `fetches`, `stale` (skipped past latency budget), and `inflated` (bytes inflated from compressed tracks). Totals and prefix tracks also report ingress `drift`/`stalls`/`timestamp_regressions` and egress `lag`/`dropped` histograms.

### Presence

Each label or tier reports `sessions_started`/`ended`, live `subscribers`, `requests`, `sent_bytes`/`received_bytes`/`transmitted_bytes`, `wire_tx`/`wire_rx`/`wire_lost`, flow-control stall counters (`credit_stalls`), `sessions_refused`, `sessions_failed`, peak concurrency (`announces_peak`, `subscriptions_peak`, `tracks_peak`), and cluster `routes` counters.

All counter tracks are compressed JSON snapshots (full frame 0 + RFC 7396 merge-patch deltas). Counters are cumulative per node identity: subtract two snapshots to compute rates, and treat a new identity, a new bucket `<epoch>`, or a decreasing counter as a reset. The on-demand presence and prefix tracks count only while someone subscribes, so never subtract across two subscriptions. See [`moq-stats`](https://docs.rs/moq-stats) for the full JSON schemas.
