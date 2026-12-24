# [M] Carry SRT ingest link stats in broadcast reports

## Goal

Each broadcast's stats track carries the round trip, loss, retransmits, too-late drops, and receive buffer of the SRT ingest connection that feeds it, alongside the MoQ uplink's `transport` section, with each SRT connection's figures isolated to the broadcast(s) it publishes.

Boundaries and non-goals: keep `transport` strictly for the MoQ uplink; do not grade `ingest` in `hang::health` (readers keep grading `transport` and `renditions` unchanged); keep `hang::echo::Snapshot` (viewer feedback) unchanged; do not wire other contribution protocols (RTMP, RTSP, WebRTC, HLS) in this quest; stay strictly additive under `phase = "additive"` (`just api-diff --deny` passes and older readers ignore the new optional `ingest` field).

## Plan

Follow-up to [moq-dev/moq#13567](https://github.com/moq-dev/moq/pull/13567) (which logged SRT link health only) and [moq-dev/moq#9776](https://github.com/moq-dev/moq/issues/9776).

Decided 2026-12-24 (maintainer, `/quest-import` of [moq-dev/moq#13572](https://github.com/moq-dev/moq/issues/13572)):

- ✅ Add an optional `ingest` section (`rtt`, `lostPackets`, `retransmittedPackets`, `droppedPackets`, `buffer`) beside `transport` in `rs/hang/src/stats.rs`, `js/hang/src/stats.ts`, and `drafts/draft-lcurley-moq-hang.md`, plus per-connection plumbing through `moq-mux` and `moq-srt` (rejected: writing SRT figures into `transport`, which describes the publisher's MoQ uplink and is graded against media counters; leaving SRT link health in logs only; using an SRT-specific extension key instead of a protocol-agnostic `ingest` section).

### 1. Hang stats schema and draft (`drafts/draft-lcurley-moq-hang.md`, `rs/hang`, `js/hang`)

Update the draft, Rust, and JS together in the same PR:

- **Draft (`drafts/draft-lcurley-moq-hang.md:483-522`)**: add optional `ingest?: Ingest` on `PublisherSnapshot` (leaving `ViewerSnapshot` untouched) and define:
  - `type Ingest = { rtt?: number, lostPackets?: number, retransmittedPackets?: number, droppedPackets?: number, buffer?: number }`
  - Document the rules beside `transport`: all values are non-negative integers `<= 2^53-1`; `rtt` (latest smoothed round-trip time) and `buffer` (latest receive buffer span) are floored milliseconds; `lostPackets`, `retransmittedPackets`, and `droppedPackets` (too-late drops) are cumulative packet counters for the contribution connection; unavailable values MUST be omitted (`null` read as absent) while known zeros MUST be explicit; gauges MUST NOT be summed across reports. Additive because older readers already ignore unknown fields.
- **Rust (`rs/hang/src/stats.rs`)**:
  - Add `#[non_exhaustive] pub struct Ingest` (`#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Default)]`, `#[serde(default, rename_all = "camelCase")]`, omitting `Copy` like `Transport` so future non-`Copy` fields stay additive) with optional fields:
    - `pub rtt: Option<Duration>` (`Option<Millis>`)
    - `pub lost_packets: Option<u64>` (`Option<Number>`)
    - `pub retransmitted_packets: Option<u64>` (`Option<Number>`)
    - `pub dropped_packets: Option<u64>` (`Option<Number>`)
    - `pub buffer: Option<Duration>` (`Option<Millis>`)
  - Add `pub(crate) fn is_empty(&self) -> bool` mirroring `Transport::is_empty`.
  - Add `#[serde(skip_serializing_if = "Ingest::is_empty")] pub ingest: Ingest` to `#[non_exhaustive] pub struct Snapshot<E = ()>` beside `transport`.
- **JS (`js/hang/src/stats.ts`, `js/hang/api/index.api.md`)**:
  - Export `IngestSchema` (mirroring `TransportSchema`, using `durationMeasurementSchema` for `rtt` and `buffer`, and `measurementSchema` for `lostPackets`, `retransmittedPackets`, `droppedPackets`) and `export type Ingest = z.infer<typeof IngestSchema>`.
  - Add `ingest: z.optional(IngestSchema)` to `SnapshotSchema` (`toJSON` / `toWire` converts `Duration` fields to floored whole milliseconds and omits `undefined` keys automatically).
  - Refresh `js/hang/api/index.api.md`.
- **Shared fixtures (`rs/hang/fixtures/stats-snapshot.json`, `rs/hang/fixtures/stats-zero.json`)**: include `ingest` in both fixtures so `rs/hang/src/snapshot.rs` and `js/hang/src/stats.test.ts` verify Rust/JS roundtrip parity, plus tests for `null`-as-absent, empty omission, and invalid/out-of-range rejection.

### 2. Per-connection plumbing in `moq-mux` (`rs/moq-mux/src/report.rs`)

Today `rs/moq-cli/src/report.rs:71-78` (`gateway`) calls `reports.update(transport)` on one shared `moq_mux::report::Reports`, which applies that single `Transport` sample to every registered catalog (`rs/moq-mux/src/report.rs:157-218`). Keep that gateway loop unchanged while letting each connection attach its own `Ingest` sample source:

- Add `#[derive(Clone, Default)] pub struct Ingest(Arc<Mutex<hang::stats::Ingest>>)` (with `Debug` and `pub fn set(&self, ingest: hang::stats::Ingest)` plus `pub(crate) fn get(&self) -> hang::stats::Ingest`).
- Give `Reports` a private `{ sessions: Arc<Mutex<Sessions>>, ingest: Option<Ingest> }` representation (invisible to `api-diff`) and add `pub fn with_ingest(mut self, ingest: Ingest) -> Self`, returning a scoped handle that shares the same `sessions` while binding `ingest` to every catalog subsequently registered through it.
- Store `ingest: Option<Ingest>` on `Stats<X>` (populated by `Reports::register` from `self.ingest.clone()`). In `Stats::snapshot`, populate `snapshot.ingest` from `self.ingest` when present (leaving `Ingest::default()` otherwise, which omits `"ingest"` on the wire).
- Lock hierarchy stays strictly `sessions` -> `writer` -> `ingest`, while `Ingest::set` acquires only the leaf `ingest` lock (no deadlock risk, no signature breaks on `Stats::update`, `Stats::finish`, or `Reports::update`). `Session::finish` automatically includes the connection's latest `ingest` in the final snapshot.

### 3. Wire SRT link health into scoped `Reports` (`rs/moq-srt`)

- **Single field mapping (`rs/moq-srt/src/health.rs`)**: expose a helper on `Health` (from `Sample::new(MediaDirection::Receive, stats)` at `health.rs:41-52`) returning `hang::stats::Ingest` with `rtt: stats.rx_average_rtt`, `lost_packets: Some(stats.rx_loss_data)`, `retransmitted_packets: Some(stats.rx_retransmit_data)`, `dropped_packets: Some(stats.rx_dropped_data)`, and `buffer: Some(stats.rx_acknowledged_time)`. Keep the handle empty before the first `SocketStatistics` arrives so `"ingest"` is omitted until measured; keep `rtt` omitted (`None`) until `rx_average_rtt` is `Some`.
- **Per-connection scoping (`rs/moq-srt/src/server.rs:856-921`)**: in `serve_publish` (which covers `Server` `Publish::accept` / `Published::serve` and `Client::pull` at `rs/moq-srt/src/dial.rs:85-95`), when `import.ingest.report` is `Some(reports)`, allocate `link = moq_mux::report::Ingest::default()` and replace `import.ingest.report` with `Some(reports.with_ingest(link.clone()))` before calling `ingest(...)`.
  - Because `import.ingest.catalog()` (`rs/moq-mux/src/ingest.rs:61-68`) propagates `report` into `catalog::Config`, all three ingest modes in `rs/moq-srt/src/ts.rs:120-171` (`ImportMode::Passthrough`, `ts::Republish` across identity rollovers at `republish.rs:61`, and `Program::All` across every program broadcast at `programs.rs:847`) inherit that connection's `Ingest` handle automatically, while concurrent or lingering SRT connections stay isolated. `rs/moq-cli/src/report.rs` (`gateway`) and `rs/moq-cli/src/srt.rs` (`listen_import`, `connect_import`) need no structural changes.
- **Final-snapshot ordering (`rs/moq-srt/src/server.rs:244-266,856-884`)**: pass `Option<moq_mux::report::Ingest>` into `settled` and `record` (`Some(link)` in `serve_publish` when reporting is enabled; `None` in `serve_subscribe` and when reporting is off), updating `link.set(health.ingest())` on each `SocketStatistics` report. Run `ingest` plus `socket.abort()` / `drop(socket)` inside `settled(...)`, and call `publisher.finish(linger)` / `publisher.finish_partial(linger)` after `settled` returns (then wait for linger/stop). That guarantees `record` has applied the connection's final `SocketStatistics` (including on short `< 250 ms` connections and cooperative `stop`) before `publisher.finish*` writes the final `stats.json` snapshot.

### 4. Docs and verification

- **Docs**: document the optional `ingest` section under Media reports in `doc/concept/stats.md` and note under `## Link health` in `doc/bin/srt.md` that `moq import --report srt` carries these figures in `ingest`.
- **Schema tests**: Rust (`rs/hang/src/snapshot.rs`) and JS (`js/hang/src/stats.test.ts`) roundtrip shared fixtures, `null`-as-absent, empty omission, and invalid-input rejection.
- **`moq-mux` unit tests (`rs/moq-mux/src/report.rs`)**: two scoped `Reports::with_ingest` handles sharing one gateway `Reports` publish isolated `ingest` measurements on both periodic `Reports::update` and `Session::finish`, while unscoped catalogs omit `ingest`.
- **`moq-srt` simulated link tests (`rs/moq-srt/src/server/link_test.rs`)**: extend the seeded bufferbloat tail-drop tests on `kio::clock::sim` with `import.ingest.report = Some(reports)` and read `stats.json` to assert:
  - moderate loss + long latency: `rtt.is_some()`, `lost_packets > 0`, `retransmitted_packets > 0`, `dropped_packets == 0`, `buffer.is_some()`;
  - heavy loss + short latency: `lost_packets > 0`, `dropped_packets > 0`;
  - two concurrent SRT connections sharing one `Reports` (clean vs impaired link) isolate their `ingest` sections;
  - `Program::All` and a short `< 250 ms` connection ending cleanly both carry final `ingest` counts in their finished `stats.json` snapshot.
- **CLI integration test (`rs/moq-cli/src/integration/report.rs` or `rs/moq-cli/src/srt/test.rs`)**: exercise `moq import --report srt` over a real relay and read back via `moq export report`, confirming both `transport` (MoQ uplink) and `ingest` (SRT leg) are populated.
- **Checks**: run `just check`, `just api-diff --deny`, and `just test interop --all` (required for wire and gateway changes).

Public API: additive `hang::stats::Ingest` struct and `Snapshot::ingest` field on `#[non_exhaustive]` `Snapshot`; additive `Stats.IngestSchema`, `Stats.Ingest`, and optional `SnapshotSchema.ingest` in `@moq/hang`; additive `moq_mux::report::Ingest` and `Reports::with_ingest`. Wire: additive optional `ingest` object on `PublisherSnapshot` in `drafts/draft-lcurley-moq-hang.md`.

## Closes

- [#13572](https://github.com/moq-dev/moq/issues/13572)

## Related

- [moq-dev/moq#13567](https://github.com/moq-dev/moq/pull/13567) - logs each SRT connection's link health and adds export wire loss
- [moq-dev/moq#9776](https://github.com/moq-dev/moq/issues/9776) - original SRT link-health issue expecting `--report` delivery
