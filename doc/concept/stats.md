---
title: Stats
description: Media quality reports and relay traffic counters published over MoQ
---

# Stats

MoQ publishes operational telemetry over MoQ itself, with no separate polling pipeline required:

1. **Media reports**: optional per-broadcast publisher stats and viewer feedback (`echo`) advertised in the `hang` catalog.
2. **Relay stats** are available as aggregate counters at [`/metrics`](/bin/relay/http#get-metrics). Embedders can publish detailed counters over MoQ with `moq-stats`.

## Media reports

A publisher can advertise a stats track (`stats: { track }`) and solicit viewer feedback (`echo: { path }`) in its `hang` catalog. Both use shared JSON snapshot schemas (`hang::{stats, echo}::Snapshot` in Rust, `Hang.{Stats, Echo}.SnapshotSchema` in `@moq/hang`) mapping catalog rendition IDs to cumulative counters plus optional transport metrics (RTT, loss, bitrate estimate).

- **CLI**: `moq import --report` and `--echo-path <path>`; `moq export --echo <name>` or `moq play --echo <name>`; read them with `moq export report`, `moq export health`, and `moq export echo`. See [Reports and feedback](/bin/cli/reports).
- **Browser**: `<moq-publish stats echo-path="...">` and `<moq-watch echo="...">`.

`.echo` feedback broadcasts are deprecated: 0.23.0 replaces them with `feedback` over pushed tracks (`push`/`listen`, `LISTEN`/`PUBLISH` on the wire). Publisher stats and health grading stay.

### Contribution link

`transport` measures the publisher's MoQ uplink. An SRT import (`moq import --report srt`) adds an `ingest` section for the connection feeding the broadcast: round trip (`rtt`), receive `buffer`, and cumulative `lostPackets`, `retransmittedPackets`, and `droppedPackets` (too late to play). It is absent for other sources and does not affect [health](#health).

### MPEG-TS sections

MPEG-TS imports add an `mpegts` section with per-PID rows (`streams`, keyed by decimal PID) carrying `track`, `class`, `units`, `quiet` (ms since last access unit), and loss counters; an SI PID's row uses `track` `.si` once it counts unplaced, damaged, or refused sections. Stream-wide ETSI TR 101 290 counters sit beside `streams`:

| Field | TR 101 290 check |
| --- | --- |
| `tsSyncLoss` | 1.1 `TS_sync_loss` |
| `syncByteError` | 1.2 `Sync_byte_error` |
| `patError` | 1.3 `PAT_error_2` |
| `continuityCountError` | 1.4 `Continuity_count_error` |
| `pmtError` | 1.5 `PMT_error_2` |
| `transportError` | 2.1 `Transport_error` |
| `crcError` | 2.2 `CRC_error` (PAT and PMT only; SI counts on its `.si` row) |
| `pcrRepetitionError` | 2.3a `PCR_repetition_error` |
| `pcrDiscontinuityIndicatorError` | 2.3b `PCR_discontinuity_indicator_error` |
| `ptsError` | 2.5 `PTS_error` |

TS exports (and `export ts --passthrough` alone) add a `release` section:

| Field | Meaning |
| --- | --- |
| `dropped` | Frames lost after the stream began (missed deadline or dropped waiting for keyframe). |
| `trimmed` | Frames dropped before the stream's first keyframe went out. |
| `gaps` | Times the source skipped media it will never deliver (upstream loss, expiry, or resubscription). |
| `margin` | Gauge (ms): least time any frame arrived before its deadline over the last second (negative if late). |
| `offset` | Gauge (ms): output clock offset from source clock plus delay (positive holds frames longer). |
| `drift` | Gauge (ppm): source clock rate against ours (positive running fast). |
| `outOfTolerance` | Measurements finding the source clock past ISO/IEC 13818-1's 30 ppm limit. |

See `moq_mux::container::ts::stats::Report` for exact field definitions.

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

The [standalone relay](/bin/relay/config#stats) collects counters for `/metrics`. It publishes no MoQ stats broadcasts and creates no stats views under session roots, mounts, or subscription prefixes.

An embedder can share a full registry between the relay and one `moq-stats` publisher. This example uses the cluster origin and a process-specific node name. Leave `stats.mode` unset.

```rust
let mut config = moq_relay::Config::default();
config.listen.config.tcp.bind = Some("127.0.0.1:4443".parse()?);
config.auth.public = vec!["cdn/acme".parse()?];

let prefix: moq_net::Prefix = ".stats".parse()?;
let settings = moq_net::stats::Config::new().with_exclude(prefix.clone());
let registry = moq_net::stats::Registry::new(settings);
let relay = moq_relay::Relay::builder(config).with_stats(registry.clone()).load().await?;
let origin = relay.cluster().origin.clone();
let stats = moq_stats::produce::Config::new(origin, registry)
    .with_prefix(prefix)
    .with_node(moq_net::Path::from_static("sjc/slot1"));
let (producer, publisher) = moq_stats::Producer::new(stats)?;
let left = relay.accepted_left();
let publish = async {
    let finish = async {
        let guard = left.await;
        producer.finish();
        guard
    };
    // Keep the guard until the publisher has written and closed its tracks.
    let ((), _guard) = tokio::join!(biased; publisher.run(), finish);
};
let mut running = std::pin::pin!(relay.run());
tokio::select! {
    result = &mut running => result?,
    () = publish => running.await?,
}
```

The producer publishes `.stats/node/sjc/slot1`. Give overlapping processes distinct names during handoff. The guard lets the publisher write its final frames while the origin and active dialed subscriptions are still available. It waits for accepted sessions and public HTTP responses to end, including the final peer drain when configured. The drain deadline still applies.

Use one drainer per full registry. `Registry::report` prunes retired entries, so another drainer could take their final counters. A publisher handles this automatically. Without one, call `report` regularly yourself.

The publisher requires a nonempty prefix excluded from metering to prevent feedback. Exclusions confer no access control. Use a dedicated origin or [grants](/bin/relay/auth) that keep non-relay publishers off the stats prefix and reserve reads for trusted subscribers. For example, scope media to `cdn/acme` and keep `.stats` at the root. Discovery of dotted paths is opt-in.

### Bucket tracks

Counters are split by **tier** (from the auth grant or `--cluster-tier`) and grouped into buckets by the first `moq_stats::produce::Config::depth` path segments:

| Track | Contents |
| --- | --- |
| `totals.json` | Cumulative totals for the whole node per tier. |
| `[<bucket>/]bucket.<epoch>.json` | Per-path traffic and per-label session presence within one bucket; discovered via `TRACKS` (`moq-lite-07`). |
| `[<label>/]presence.json` | On-demand session presence for one stats label. |
| `[<label>/]outcomes.json` | On-demand session outcomes for one stats label. Only on the whole node's broadcast. |
| `[<path>/]prefix.json` | On-demand traffic rollup for a broadcast prefix and its children. |

`moq_net::stats::Config::max_entries_per_prefix` limits how many paths the registry counts separately directly beneath a prefix (default 256). Additional paths roll up to the parent while totals remain exact.

### Traffic

Each `publisher` (egress) and `subscriber` (ingress) entry reports cumulative counters:

| Field | Counts |
| --- | --- |
| `announces_started` / `announces_ended` | Announces and unannounces of the broadcast. |
| `announced_bytes` | Broadcast name length summed over each announce and unannounce (excluded from `bytes`). |
| `broadcasts_started` / `broadcasts_ended` | Egress only: a session's first subscription to the broadcast and its last closing (live viewers = started minus ended). |
| `subscriptions_started` / `subscriptions_ended` | Track subscriptions opened and closed. |
| `fetches` | Group fetches requested, including misses and bounded `moq-lite-07` subscriptions (payload still counts in `bytes`/`frames`/`groups`). |
| `bytes` / `frames` / `groups` | Payload delivered (`bytes` includes datagram payloads). |
| `datagrams` | Datagrams of datagram tracks delivered (counted separately from `groups`/`frames`). |
| `inflated` | Bytes inflated from compressed groups for plain readers (counted once per group; excluded from `bytes`). |
| `stale` | Payload skipped past a subscriber's latency budget (`bytes`, `frames`, `groups`; disjoint from top-level counters). |
| `lag` | Egress only (totals and prefix tracks): histogram of live bytes by gap from newest acknowledged frame to newest group's highest timestamp (or stall time). |
| `dropped` | Egress only (totals and prefix tracks): incomplete frames when a group stream ends (`bytes` counts unacknowledged suffix only). |
| `drift` | Ingress only (totals and prefix tracks): histogram of complete live frame bytes by arrival lateness against the track's 60 s best pace. |
| `timestamp_regressions` | Ingress only (totals and prefix tracks): live timed frames whose timestamp regressed below the prior group's newest. |
| `stalls` | Ingress only (totals and prefix tracks): gaps over 1 s between complete frames on a publisher's active timed tracks. |

`lag` and `drift` histograms count bytes in disjoint buckets keyed by exclusive upper edge (`50ms`, `100ms`, `250ms`, `500ms`, `1s`, `2s`, `5s`, `inf`); empty buckets are omitted.

Each per-path `Usage` value also carries two live fields alongside its cumulative counters:

- `publishers` (ingress only): sorted, deduplicated opaque publisher IDs currently active on that path, capped at 64 IDs and omitted when empty. Appears in bucket `paths` entries and in prefix `self` and `children` entries.
- `announced`: Unix timestamps in milliseconds (`{ publisher?, subscriber? }`) recording when each side began holding the path announced on bucket `paths` entries.

### Presence

Each label or tier reports session, wire, and routing counters:

| Field | Counts |
| --- | --- |
| `sessions_started` / `sessions_ended` | Connects and disconnects under the tier and label. |
| `subscribers` | Gauge: connected sessions with an active stream or datagram subscription. |
| `requests` | Admitted HTTP `/fetch` and `/announced` exchanges (never start or end a session). |
| `sent_bytes` / `received_bytes` / `transmitted_bytes` | Acknowledged payload sent, payload received, and payload first put on the wire (delta of `wire_tx - transmitted_bytes` is transport overhead). |
| `wire_tx` / `wire_rx` / `wire_lost` | Transport bytes sent, received, and declared lost by QUIC (or resent by an SRT export). |
| `cwnd_blocked_us` / `pacing_blocked_us` | Microseconds writes waited on congestion window or pacer (omitted while zero). |
| `credit_stalls` / `credit_stalled_us` | Episodes and microseconds writes blocked on peer connection flow-control credit (`MAX_DATA`). |
| `credit_held_readers_us` / `credit_held_evicted_us` | Microseconds the receive window was held by lagging or evicted readers. |
| `sessions_refused` | Pre-admission refusals by reason: `refused`, `unavailable`, `request`, `forbidden`, `membership`, `expired`, `limit` (too many live sessions). |
| `sessions_failed` | Abnormal closes of admitted sessions by kind: `idle_timeout`, `transport`, `expired`, `protocol_violation`, `unauthorized`, `too_many_requests`, and `application` for any other. |
| `announces_peak` / `subscriptions_peak` / `tracks_peak` | Highest simultaneous counts held by any single session (compare with `[limits.*]`). |
| `routes` | Cluster routing counters: `changed`, `rewritten`, `sent`/`received` (`dead`, `drain`), `refused` (`path`, `scope`, `looped`), and `closed` (`stalled`, `malformed`, `role`, `unasked`, `other`). |

Counter tracks (`totals.json`, `bucket.<epoch>.json`, `presence.json`, `prefix.json`) are compressed JSON snapshots (full frame 0 + RFC 7396 merge-patch deltas), whereas `outcomes.json` is an append stream (`moq_json::stream`, one outcome per frame, one group per nonempty interval). Counters are cumulative per node identity: subtract two snapshots to compute rates, and treat a new identity, a new bucket `<epoch>`, or a decreasing counter as a reset. The on-demand presence and prefix tracks count only while someone subscribes, so never subtract across two subscriptions. See [`moq-stats`](https://docs.rs/moq-stats) for the full JSON schemas.
