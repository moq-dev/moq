# [S] Emit HLS listener and served-byte telemetry in moq export hls --metrics

## Goal

Extend `moq export --metrics` (`schema.version = 1`) for `export hls` with bound HTTP/HTTPS listener reporting and cumulative served HTTP payload byte accounting (split by `playlist`, `init`, and `media` segments/parts) via monotonic counters on `moq_hls::Server`, while preserving classic and blocking-reload LL-HLS behavior and the no-remote-IP redaction contract.

Non-goals:
- Do not emit peer remote IP addresses or query/auth credentials anywhere in `moq --metrics` (keep the no-remote-IP policy settled in [cli-metrics-lifecycle-telemetry.md](/quest/0.23.x/cli-metrics-lifecycle-telemetry.md)).
- Do not classify served bytes with a `moq-cli` path-regex Axum middleware; single-source classification from `moq_hls`'s `Route` handling.
- Do not break `schema.version = 1` or alter classic/LL-HLS wire behavior, headers, status codes, or blocking-reload latency.

## Plan

Decided 2026-12-31 (maintainer, `/quest-import` triage of [#15050](https://github.com/moq-dev/moq/issues/15050)): plan `[S]` in `0.23.x`, keeping the settled no-remote-IP redaction policy from [cli-metrics-lifecycle-telemetry.md](/quest/0.23.x/cli-metrics-lifecycle-telemetry.md) (reusing its `connected`/`accepted`/`listening` envelope rather than emitting peer remote IPs) and adding monotonic served-byte counters on `moq_hls::Server` (public additive Rust API, single-sourced from `Route` classification) rather than a `moq-cli` path-regex middleware (rejected: `moq-cli` Axum middleware, opt-in peer IP reporting).

Verified state on `main`:
- `rs/moq-cli/src/main.rs:1589-1598` already wraps `ExportSink::Hls` in `with_metrics(metrics_path.clone(), "export", finishing.lifecycle.clone(), hls::export(...))`, and `metrics::Lifecycle` exists in `rs/moq-cli/src/metrics.rs:180-258`, while the replayable `listening` hub and `connected`/`accepted`/stage-scoped `subscribed` NDJSON records are introduced by [cli-metrics-lifecycle-telemetry.md](/quest/0.23.x/cli-metrics-lifecycle-telemetry.md).
- `rs/moq-cli/src/hls.rs:210-318` binds the HLS listener via `moq_tokio::bind::tcp(listen)` at line 315 without reporting `listener.local_addr()` through `metrics::Lifecycle` or emitting served-byte totals in `export hls`'s `summary`.
- `rs/moq-hls/src/server/mod.rs:547-585` and `rs/moq-hls/src/server/routes.rs:219-680` dispatch every HLS HTTP request through `Server::respond(&self, route: &Route, request: Request<'_>)` across `Resource::Master`, `Resource::Media`, `Resource::Init`, `Resource::Segment`, and `Resource::Part` (including whole, ranged, text, and streaming responses) without counting streamed response-body bytes.

Settled additive design:

- **Monotonic served-byte counters on `moq_hls::Server` (`rs/moq-hls/src/server/mod.rs`, `rs/moq-hls/src/server/routes.rs`)**:
  - Add a strictly additive public snapshot API on `moq_hls::Server` backed by lock-free monotonic `AtomicU64` counters on `Server`'s `Inner`, split by `Route` `Resource` classification into:
    - `playlist`: `Resource::Master` and `Resource::Media` (covering master, live/LL-HLS media, and VOD playlists),
    - `init`: `Resource::Init`,
    - `media`: `Resource::Segment` and `Resource::Part` (covering whole, ranged, text, and streaming responses).
  - Count HTTP response-body bytes handed to the HTTP stack on `200 OK` and `206 Partial Content` responses by wrapping the response body and incrementing the category counter as frames are polled/emitted (never from `Content-Length`). Because listed segments, parts, inits, ranges, and playlists (`m3u8`, `media_bytes`, `segment_bytes`, `text_bytes` in `rs/moq-hls/src/server/routes.rs:944-995`) are single in-memory buffers, split large buffered frames into bounded chunks (e.g. 64 KiB) inside the counting `http_body::Body` wrapper so an aborted mid-transfer download stops counting once the HTTP stack stops polling (bounded to at most one chunk plus kernel/HTTP send-buffer granularity rather than the entire segment). Exclude HTTP headers and all `304`, `4xx`, and `5xx` response bodies.
  - Keep classic HLS and blocking-reload LL-HLS (`_HLS_msn`/`_HLS_part`) response headers, status codes, streaming behavior, and latency unchanged.

- **Bound listener and served-byte summary in `moq export hls --metrics` (`rs/moq-cli/src/hls.rs`, `rs/moq-cli/src/main.rs`, `rs/moq-cli/src/metrics.rs`)**:
  - Report `listener.local_addr()` (`rs/moq-cli/src/hls.rs:315`) through `metrics::Lifecycle`'s `listening` hub (`kind: "http"` or `"https"` based on TLS configuration, covering ephemeral `:0` binds), reusing the `connected`/`accepted`/`listening`/`subscribed` envelope and no-remote-IP redaction contract from [cli-metrics-lifecycle-telemetry.md](/quest/0.23.x/cli-metrics-lifecycle-telemetry.md). Because `with_metrics` (`rs/moq-cli/src/main.rs:1283-1285`) attaches the `Writer` before polling `hls::export`, ensure listeners registered on `metrics::Lifecycle` after a `Writer` attaches are delivered live to attached writers as well as recorded in the replayable list (or bind the HLS listener before attaching the writer).
  - Serialize `moq_hls::Server`'s cumulative served payload byte snapshot (`playlist`, `init`, and `media`) as an additive optional field (omitted on non-HLS exports via `#[serde(skip_serializing_if = "Option::is_none")]`, `#[serde(rename_all = "camelCase")]`) on `export hls`'s final `summary` record under `schema.version = 1`, flushed on normal completion, error, or signal abort.

- **Tests, docs, and verification**:
  - Add unit and integration tests in `moq-hls` and `moq-cli` covering:
    - `playlist` (`master`/`media`/`vod`), `init`, and `media` (`segment`/`part`/`whole`/`ranged`) byte classification and monotonic accumulation,
    - aborted mid-transfer response counting (both streaming segments and chunked multi-chunk buffered segments stop counting once polling stops, rather than counting full `Content-Length`),
    - `304`, `404`, and other `4xx`/`5xx` exclusion plus HTTP header exclusion,
    - classic HLS and blocking-reload LL-HLS (`_HLS_msn`/`_HLS_part`) parity,
    - `export hls --metrics` ephemeral `:0` HTTP/HTTPS `listening` record emission (verifying live delivery when bound inside `hls::export` after `with_metrics` attaches), final `summary` byte snapshot, and no-remote-IP redaction assertions.
  - Document the additive `export hls` `--metrics` summary fields alongside `--metrics` docs in `doc/bin/cli/export.md` (where applicable).
  - Run `just rs fast moq-hls`, `just rs fast moq-cli`, `just api-diff --deny`, `just check`, and `just ci`.

Public API: additive on moq_hls::Server and moq --metrics schema.version = 1. Wire: none.

## Required

- [Emit typed lifecycle and encoder telemetry in moq --metrics](/quest/0.23.x/cli-metrics-lifecycle-telemetry.md) - introduces the replayable `listening` hub on `metrics::Lifecycle` and the `connected`/`accepted`/`subscribed` `--metrics` NDJSON envelope that `export hls` reuses

## Closes

- [#15050](https://github.com/moq-dev/moq/issues/15050)
