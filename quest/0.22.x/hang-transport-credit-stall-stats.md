# [S] Add creditStalls, creditStalled, and transport to Rust and JS hang::stats::Transport

## Goal

Carry `MAX_DATA` flow-control credit stalls and transport kind in `hang::stats::Transport` across both Rust and JS so `moq.pro` connection-health views and `hang.live` reports can distinguish WebSocket/QMux fallback or connection credit stalls from packet loss or encoder starvation, without breaking older readers on unknown transport kinds.

## Plan

Decided 2026-12-25 (maintainer, `/quest-plan` resilience & observability audit):
- ✅ Add optional `creditStalls`, `creditStalled`, and `transport` to both Rust (`rs/hang`) and JS (`js/hang`) `hang::stats::Transport` in the same PR (per `AGENTS.md` Cross-Package Sync), keeping all fields optional/`#[non_exhaustive]` for `0.22.x` compatibility (rejected: skipping `hang::stats::Transport` changes; JS-only update).

Verified state on `main`:
- `js/net/src/connection/stats.ts:39-44` already collects `creditStalls` and `creditStalled`, and `Connection.transport` exposes `"webtransport" | "websocket"`, yet `js/hang/src/report.ts:24-43` and `js/hang/src/stats.ts:14-35` (`TransportSchema`) omit them.
- `rs/hang/src/stats.rs:59-105` defines `#[non_exhaustive] pub struct Transport` with `#[serde(default, rename_all = "camelCase")]` and `Option<Duration>` encoded as whole milliseconds via `Option<Millis>` (`rtt`, `uptime`, `age`), mirroring `js/hang/src/stats.ts` (`durationMeasurementSchema`).
- `rs/moq-tokio/src/client.rs:817-842` supports `Quic`, `WebTransport`, `WebSocket`, `Tcp`, `Tls`, and `Unix` transports; a closed JS `z.enum` would fail to parse an entire stats snapshot if a peer reported another or future transport kind.

Implementation:
- **Rust (`rs/hang/src/stats.rs`, `rs/moq-mux/src/report.rs`)**:
  - Add additive optional fields to `#[non_exhaustive] pub struct Transport`:
    - `pub credit_stalls: Option<u64>` (`#[serde_as(as = "Option<Number>")]`, `skip_serializing_if = "Option::is_none"`)
    - `pub credit_stalled: Option<Duration>` (`#[serde_as(as = "Option<Millis>")]`, `skip_serializing_if = "Option::is_none"`)
    - `pub transport: Option<TransportKind>` (`#[non_exhaustive]` covering `"quic"`, `"webtransport"`, `"websocket"`, `"tcp"`, `"tls"`, `"unix"`, with custom deserialize that decodes any unknown transport string as `None` rather than failing the snapshot)
  - Update `Transport::is_empty()` and wire Rust report producers (`rs/moq-mux/src/report.rs` and `moq-net::session::Stats` / `moq-tokio` transport mappers) to populate them when available.
- **JS (`js/hang/src/stats.ts`, `js/hang/src/report.ts`, `js/publish`, `js/watch`)**:
  - Add matching optional fields to `TransportSchema`:
    - `creditStalls: measurementSchema`
    - `creditStalled: durationMeasurementSchema`
    - `transport`: accepts `"quic" | "webtransport" | "websocket" | "tcp" | "tls" | "unix"` and decodes any unknown string as `undefined` (via `z.catch(..., undefined)`) so future transport names never fail the whole snapshot.
  - Update `Report.transport()` (`js/hang/src/report.ts:24`) to populate `creditStalls` and `creditStalled` (in whole milliseconds via `Math.floor(sample.creditStalled.asMillis())`) from `sample` and optional `transport` kind when supplied by callers (`js/publish`, `js/watch`).
- Keep `hang::health` grading compatible with both older snapshots omitting the new fields and new snapshots carrying them.

Verification:
- Round-trip cross-language serialization tests in `rs/hang` and `js/hang` confirming camelCase JSON wire parity (`creditStalls`, `creditStalled`, `transport`), omission when `None`/`undefined`, backwards-compatible parsing of older reports without the new fields, and graceful fallback to `None`/`undefined` on an unknown transport string.
- Update `js/hang/api/index.api.md` via `just js fix`.
- Run `quest gate just api-diff --deny`, `quest gate cargo test -p hang -p moq-mux`, and `quest gate just js test`.

Public API: additive (`#[non_exhaustive]` fields on `hang::stats::Transport` and `TransportKind` in Rust; optional schema fields and optional `transport` parameter in `@moq/hang`). Wire: additive optional JSON fields on `stats.json` / `.echo` tracks; unknown transport values decode as absent.
