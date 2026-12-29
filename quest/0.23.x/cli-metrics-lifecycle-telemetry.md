# [M] Emit typed lifecycle and encoder telemetry in moq --metrics

## Goal

Extend [PR #14762](https://github.com/moq-dev/moq/pull/14762)'s versioned `moq --metrics` NDJSON envelope (`schema.version = 1`) with typed lifecycle records (`listening`, `connected`, `accepted`, `subscribed`, `estimate`) and `schema.media` video encoder fields across `moq play`, `moq import`, and `moq export`, so benchmark and automation harnesses (including `moq-dev/bench` and `moq-cli`'s own integration tests) never scrape `RUST_LOG` debug or trace output.

Non-goals:
- Keep `moq --metrics` an append-only event stream for one CLI process; relay readiness and control-plane HTTP state live in [relay-listener-and-peer-telemetry.md](/quest/0.23.x/relay-listener-and-peer-telemetry.md).
- Keep `schema.version = 1` strictly additive (no breaking field renames, no `--log-format json` flag, no wire changes).
- Retain existing `tracing` log lines during rollout so downstream harnesses can drop their `RUST_LOG` fallback only after every required path emits and verifies the new records.

## Plan

Decided 2026-12-28 (maintainer, `/quest-import` triage of [#14879](https://github.com/moq-dev/moq/issues/14879)): split structured telemetry into two strictly additive `0.23.x` quests separating CLI append-only NDJSON events (this quest) from `moq-relay` readiness and internal HTTP JSON ([relay-listener-and-peer-telemetry.md](/quest/0.23.x/relay-listener-and-peer-telemetry.md)) (rejected: `--log-format json` tracing, bundling relay control-plane state into `--metrics`, or placing in `0.22.x` / `0.24`).

Verified state on `main`:
- `rs/moq-cli/src/metrics.rs:28-90` defines `Schema` (`version = 1`, `command`, `session`, `transport`, `media`), `Transport` (`kind`, `version`, `peerImplementation`), and `Media`/`Video`/`VideoRendition` (`rendition`, `codec`, `decoder`, with no `encoder` field and no population on `import`).
- `rs/moq-cli/src/main.rs:193` logs `listening` (QUIC) and `rs/moq-cli/src/web.rs:97-109` binds the paired HTTP/HTTPS listener without returning its bound `web::Addrs` to `spawn_server`; `spawn_moq` runs before `play::run` or `spawn_stages` creates any `metrics::Writer`.
- `rs/moq-cli/src/publish/file.rs:466` logs `encoding the video file` / `encoding the test pattern` with `encoder = name` (from `moq_video::encode::Producer::name()`), while `Files::run` writes `start` and `summary` without populating `schema.media`.
- `rs/moq-cli/src/inbound.rs:34-41` reads inbound sessions' send estimates (`Inbound::highest`), and `rs/moq-net/src/model/bandwidth.rs:336` logs `"adopted send estimate"` (formerly `"inbound send estimate"`) at `trace` level whenever `Adoption::set` updates `Adopters::estimate`.
- `rs/moq-net/src/lite/subscriber/subscribe.rs:1516` and `rs/moq-net/src/ietf/subscriber/plan.rs:1532` log `"subscribe started"`; `rs/moq-net/src/lite/subscriber/ingest.rs:105` logs `"received peer setup"`; `rs/moq-tokio/src/quic/backend.rs:1421` logs `"accepted"` with `host`, `ip`, and `alpn`; `rs/moq-tokio/src/failover.rs:362` and `rs/moq-tokio/src/client.rs:792` log `"connected"`.

Settled additive NDJSON contract (`schema.version = 1`, `#[serde(rename_all = "camelCase")]`, `Envelope { schema, type, ..payload }`):

- **Stream format, units, ordering, lifetime, and unknown-record tolerance (`rs/moq-cli/src/metrics.rs`)**:
  - Keep `Writer` an append-only, line-buffered, flushed-per-line regular file (`check_paths` / `check_destination`), so an interrupted run preserves every complete JSON line written so far.
  - Every record carries an explicit top-level `type` (`"listening"`, `"connected"`, `"accepted"`, `"subscribed"`, `"estimate"`, alongside existing `"start"`, `"frame"`, `"sample"`, `"summary"`). External consumers that filter on known `type` values ignore unknown record types, and in-repo integration tests that currently assume every pre-summary line is a `frame` (`rs/moq-cli/src/integration/files.rs:191-215` and `rs/moq-cli/src/integration/testsrc.rs:121-130`) are updated to filter on `type == "frame"`. Every new optional field uses `#[serde(skip_serializing_if = "Option::is_none")]` (or `Vec::is_empty`), leaving existing `play` `frame`/`sample`/`summary` and `import raw` `start`/`summary` payloads unchanged when the new fields are absent.
  - **Units**: `startedMs`, `finishedMs`, `wall`, `start`, and `clock` are Unix milliseconds (`f64`); `at` is monotonic milliseconds since `Writer` creation (`f64`, via `Writer::elapsed_ms()`); bandwidth rates (`rateBps`) are unsigned integer bits per second (`u64`, via `moq_net::bandwidth::Rate::as_bps()`).
  - **Ordering and lifetime**:
    1. `listening` records emit first, as soon as each `Writer` attaches (replaying every listener already bound by `spawn_server` before any stage record such as `start`, `frame`, or `sample`).
    2. `connected` emits for each observed established dial/reconnect/migration (coalescing rapid reconnects between wakes into the latest observation, with skipped sessions visible as a jump in `connects`), and `accepted` emits for each established inbound peer on `--listen`, always after `listening`.
    3. `subscribed` emits when a track subscription begins (and again on resubscribe or rendition switch).
    4. `estimate` emits when the active send-rate estimate changes (including transitions between `Some` and `None`) while the stage runs.
    5. `summary` remains the single final record (`schema.session.finishedMs`, `schema.session.status` in `"ok" | "aborted" | "error"`, plus optional `droppedEvents` when nonzero), written on normal completion, error, signal abort, or `Writer::drop` after all earlier lifecycle records are flushed.
  - **Privacy and redaction**:
    - Never emit URL query strings, `?jwt=` parameters, SETUP `token` values, userinfo, or raw credentials anywhere in `schema` or record payloads (following [url-redaction-and-auth-renew.md](/quest/0.23.x/url-redaction-and-auth-renew.md)).
    - Never emit peer remote IP addresses anywhere in `moq --metrics` so shared `.ndjson` benchmark artifacts cannot leak client or server IPs. `listening` reports only this process's own bound local `addr`; `connected` emits `host` only when the dialed target's host is a DNS name and not an IP literal under any scheme (reparse `Host::Domain` through `https://{host}/` as `rs/moq-net/src/reconnect/redirect.rs:115-127` does so non-special schemes such as `moqt://`, `moql://`, `tcp://`, and `tls://` and alternate IPv4 spellings such as `127.1` are caught and omitted; omit if reparsing fails or yields `Ipv4`/`Ipv6`) alongside optional `addressFamily` (`"ipv4" | "ipv6" | "unix"`); `accepted` reports `transport`, `version`, `alpn`, `peerImplementation`, optional `serverName` (TLS SNI), `path` (query stripped), and `role`, with no remote IP.

- **Typed lifecycle record payloads (`rs/moq-cli/src/metrics.rs`)**:
  - `type: "listening"`: `{ at, kind, addr }`
    - `kind`: `"quic" | "http" | "https" | "tcp" | "tls" | "unix"`.
    - `addr`: resolved local socket address string (e.g. `"127.0.0.1:41234"`, `"[::1]:41234"`) or Unix socket path, covering ephemeral `:0` binds.
    - Return bound `web::Addrs` alongside the future from `rs/moq-cli/src/web.rs::bind`, and collect `listener.local_addr()` (QUIC), `listener.tcp_local_addr()` (`tcp` or `tls`), configured Unix socket path (`unix`), and `web::Addrs` (`http`/`https`) in `spawn_server` (`rs/moq-cli/src/main.rs:192-203`).
  - `type: "connected"`: `{ at, connects, transport, version, alpn?, peerImplementation?, host?, addressFamily? }`
    - Driven by `Monitor::lifecycle()` in `rs/moq-cli/src/main.rs` and `rs/moq-cli/src/play/` (watching `Phase::Connected`, `Phase::Migrating`, and `Observation::connects`; because `Monitor::lifecycle()` coalesces rapid transitions, skipped intermediate sessions surface as a jump in `connects`).
    - Add an awaitable `Monitor::wait_peer_implementation()` (or equivalent async helper on `moq_tokio::connection::Monitor`) so `moq-cli` awaits peer SETUP arrival reactively without polling and emits/refreshes `peerImplementation` reliably.
    - `transport` uses `moq_tokio::Transport::as_str()` (`"quic" | "webtransport" | "websocket" | "tcp" | "tls" | "unix"`); `version` uses `moq_net::Version::to_string()`; `host` comes from the live session's redacted dialed host (reflecting GOAWAY redirects) and is included only when reparsing `https://{host}/` yields a DNS `Host::Domain` (never IP literals under any scheme, userinfo, path, or query).
    - Keep `schema.transport` refreshed on the envelope with the latest established `kind`, `version`, and `peerImplementation` (leaving `schema.transport` extensible for future transport attributes such as `congestionControl` when [report-congestion-controller.md](/quest/0.24/report-congestion-controller.md) lands).
    - Add strictly additive optional fields on `#[non_exhaustive]` `moq_tokio::connection::Snapshot` (populated from `moq_tokio::client::DialInfo`) for negotiated `alpn`, resolved `address_family`, and redacted dialed DNS `host` (following GOAWAY redirects, omitting IP literals under every scheme).
  - `type: "accepted"`: `{ at, transport, version, alpn?, peerImplementation?, serverName?, path?, role? }`
    - Emitted from `Serving::serve_client` (`rs/moq-cli/src/main.rs:253-325`) once `request.ok()` establishes a client session (excluding refused requests and LAN mesh peers), and updates `schema.transport` on `--listen` invocations that have no `--connect` dial.
    - `transport: "webtransport"` unambiguously identifies HTTP/3 WebTransport (retiring the `alpn=h3` log grep), while `alpn` carries `request.link().alpn` (TLS ALPN on raw QUIC and `tls://`, negotiated subprotocol on WebTransport and WebSocket; omitted when `None`). `path` is `request.path()` (query stripped).
  - `type: "subscribed"`: `{ at, broadcast, track, kind? }`
    - `kind`: optional `"catalog" | "audio" | "video" | "text"`.
    - Scoped to the stage that subscribed (never broadcast to sibling stages' `--metrics` files in multi-stage invocations).
    - Emitted when live track subscriptions start in `moq play` (both `--connect` and `--listen`, via `moq_watch::Player` notifications covering catalog, audio, video, and text tracks) and across `moq export` sinks via a shared observer on `moq_mux::Source` / `subscribe.rs` (covering container exports and gateway exports such as HLS, RTMP, SRT, WebRTC, and archive that subscribe through `Source` or `origin::Consumer`).
  - `type: "estimate"`: `{ at, source?, rateBps? }`
    - `source`: optional `"uplink" | "inbound"`, omitted when `rateBps` is absent.
    - `rateBps`: `Option<u64>` (`Rate::as_bps()`, omitted when cleared or unavailable so consumers distinguish an absent estimate from zero).
    - Observe passively with no polling timer and zero side effect on bandwidth demand: expose a passive watcher on `moq_net::bandwidth::Allocator` (`rs/moq-net/src/model/bandwidth.rs`) backed strictly by `ConsumerPassive` (never calling `Weak::consume()`, which raises demand) so `Adoption::poll`'s `wanted` stays `false` when no encoder reserved a track. Have `Adopters` publish the winning `(Side, Rate)` pair alongside `estimate` so the watcher reports accurate `source` (`Side::Dialed` or fixed `Source::Whole`/`Source::Held` -> `"uplink"`, `Side::Accepted` -> `"inbound"`) even when `--listen` and `--connect` share one allocator and the relay stops reading. Deduplicate identical consecutive values and always emit transitions between `None` and `Some`.

- **Publisher `schema.media` video encoder metadata (`rs/moq-cli/src/metrics.rs`, `rs/moq-cli/src/publish/`)**:
  - On `metrics::VideoRendition` (`rs/moq-cli/src/metrics.rs:84-90`), change `decoder` to `Option<String>` and add `encoder: Option<String>` (both `#[serde(skip_serializing_if = "Option::is_none")]`). `play` always sets `decoder: Some(...)` and `encoder: None`, keeping `play` JSON byte-for-byte identical.
  - Encoding `import` subcommands (`import raw`, `import testsrc`, `import capture`) populate `schema.media` (`moq`, `implementation`, `start`, and `video`, leaving `audio: None` so importers do not emit zeroed playout counters):
    - Pass the `metrics::Writer` into `Files::testsrc` just like `Files::open` (removing the `metrics: None` split at `rs/moq-cli/src/publish/file.rs:264`) so both `import raw` and `import testsrc` emit `schema.media.video` before their `start` record and on `summary`.
    - For `import capture`, pass a shared `schema.media` slot from `with_metrics` into `Publish::capture` so `summary` carries its opened video encoder metadata too.
    - Record each rung's `rendition`, `codec`, and `encoder` (from `moq_video::encode::Producer::name()`, with `decoder: None`). Because `Producer::name()` can change if a bandwidth-disabled rung reopens on a different backend (`rs/moq-video/src/encode/producer.rs:389-390`), re-read `Producer::name()` before `summary` and append any changed `VideoRendition` to `schema.media.video.renditions` (deduplicated, capped at 64, matching `Video::playing` for decoders).

- **Shared lifecycle event hub and bounded overflow (`rs/moq-cli/src/metrics.rs`, `rs/moq-cli/src/main.rs`)**:
  - Extend `metrics::Lifecycle` (created before `spawn_moq` in both `run_play` and `run_stages`) with:
    - a replayable list of bound `listening` records (replayed when each `Writer` attaches),
    - a latest-value-only watch slot for process-wide `estimate` updates (never queuing stale estimates), and
    - a bounded per-writer event channel (`try_send`) for process-wide `connected` and `accepted` records so transport and session tasks never block on disk I/O and peer-driven reconnect storms remain bounded in memory. If the bounded channel is full, drop the excess event and increment a per-writer `droppedEvents` counter serialized as optional `droppedEvents` (omitted when zero) on the final `summary` record.
  - Keep `subscribed` stage-local: write it only to the `Writer` owned by the stage that subscribed, never fanned out across sibling stages.
  - Attach `play::file::Writers`, `play::metrics::Metrics`, `publish::file::Files`, and `with_metrics` to the hub so lifecycle records flush promptly during the run rather than buffering until exit.

- **Tests, fixtures, and docs**:
  - Update existing tests that assume every pre-summary line is a `frame`: `rs/moq-cli/src/integration/files.rs:191-215` and `rs/moq-cli/src/integration/testsrc.rs:121-130` (filtering on `type == "frame"`), and verify `test/audio-quality/clients/js/` readers tolerate unknown record types.
  - Add exact-head unit and integration tests in `rs/moq-cli` covering:
    - `import raw` and `import testsrc` (`listening`, `accepted`/`connected`, `schema.media.video.encoder` on `start` and `summary`, encoder change on rung reopen, `estimate` source transitions including `--listen` + `--connect` fallback and missing-estimate omission).
    - `play` (file output and headless `--video off`, both dialing and `--listen` with `listening`, `accepted`, `subscribed`, `frame`/`sample`, and `summary`).
    - `export` (container and gateway sinks with `listening`/`connected`, stage-scoped `subscribed`, and `summary`, plus a multi-stage test verifying `subscribed` stays isolated per stage file).
    - Multiple listeners (`:0` QUIC + HTTP/HTTPS), reconnects/migrations (including coalesced `connects` jumps and GOAWAY redirect `host` updates), bounded-channel overflow (`droppedEvents` reported without blocking), partial/interrupted runs (signal abort and startup/runtime failure), unknown-record tolerance, and redaction assertions (verifying `?jwt=`, SETUP tokens, and remote IPs, including dialed IP-literal targets across `https://`, `moqt://`, and `tcp://` as well as shorthand IPv4 spellings like `127.1`, never appear in `--metrics` NDJSON output).
  - Migrate `rs/moq-cli/src/integration/files.rs` and `rs/moq-cli/src/integration/adapt.rs` assertions where appropriate to verify the structured `--metrics` records instead of scraping `RUST_LOG`.
  - Document the new additive lifecycle records and `schema.media` encoder fields in `doc/bin/cli/play.md` (and `doc/bin/cli/import.md` / `doc/bin/cli/export.md` where `--metrics` is documented).
  - Run `just rs fast moq-net`, `just rs fast moq-tokio`, `just rs fast moq-cli`, `just api-diff --deny` (once `version.json` is in `additive`), and `quest gate just ci`.

Public API: additive CLI --metrics NDJSON schema fields/records, plus additive Rust APIs (`moq_net::bandwidth::Allocator` passive estimate watcher and `moq_tokio::connection::{Monitor, Snapshot}` fields/helpers). Wire: none.

## Closes

- [#14879](https://github.com/moq-dev/moq/issues/14879)

## Related

- [Expose moq-relay bound listeners and peer metadata as structured JSON](/quest/0.23.x/relay-listener-and-peer-telemetry.md) - sibling quest covering `moq-relay` `--ready-file`, `/listeners`, and `/sessions` peer/ALPN/version/implementation metadata
- [Report active QUIC congestion controller in session stats and CLI metrics](/quest/0.24/report-congestion-controller.md) - adds optional `congestionControl` to `moq play` metrics and relay `/sessions`
- [Redesign URL redaction and cross-language JWT renewal in 0.23](/quest/0.23.x/url-redaction-and-auth-renew.md) - shared URL credential redaction conventions
