# [S] Expose moq-relay bound listeners and peer metadata as structured JSON

## Goal

Expose `moq-relay`'s ephemeral `:0` bound listener addresses (via an opt-in `--ready-file` written atomically once startup completes and an internal `GET /listeners` JSON route) and complete accepted peer/ALPN/protocol/implementation metadata on internal `GET /sessions`, so operators and benchmark harnesses never parse relay `RUST_LOG` output.

Non-goals:
- Keep relay process readiness and control-plane state out of any CLI-style `--metrics` NDJSON stream; append-only CLI lifecycle events live in [cli-metrics-lifecycle-telemetry.md](/quest/0.23.x/cli-metrics-lifecycle-telemetry.md).
- Keep all changes strictly additive on `moq-relay`'s CLI/config/TOML, Rust API, and internal HTTP JSON; do not alter public HTTP routes, `/ready`'s plain-text `200`/`503` load-balancer contract, wire formats, or existing tracing log lines.
- Keep `/listeners` and `/sessions` exclusively on the trusted-plane `[internal]` listener (never on public `[web.http]` / `[web.https]`).

## Plan

Decided 2026-12-28 (maintainer, `/quest-import` triage of [#14879](https://github.com/moq-dev/moq/issues/14879)): split structured telemetry into two strictly additive `0.23.x` quests separating `moq-relay` readiness and internal HTTP JSON (this quest) from CLI append-only NDJSON events ([cli-metrics-lifecycle-telemetry.md](/quest/0.23.x/cli-metrics-lifecycle-telemetry.md)) (rejected: `--log-format json` tracing, bundling relay state into `--metrics`, or placing in `0.22.x` / `0.24`).

Verified state on `main`:
- `rs/moq-relay/src/relay.rs:526-530` logs `listening` with `kind = "quic"` and `kind = "cluster"`, `rs/moq-relay/src/web.rs:395-449` logs `kind = "http"` and `kind = "https"`, and `rs/moq-relay/src/internal.rs:149` logs `kind = "internal"` (`rs/moq-tokio/src/server.rs:1253,1268` logs `listening (tcp)` and `listening (unix)`). `Relay` already exposes `quic_addr()`, `cluster_addr()`, `web_addrs()`, `tcp_addr()`, and `internal().addr()` (`rs/moq-relay/src/relay.rs:578-596,681`), while Unix socket bind path lives on `config.listen.config.unix.bind`.
- `rs/moq-relay/src/relay.rs:887-915` signals readiness (`ready.send_replace(Startup::Serving)` and `sd_notify::Ready`) only after all listeners bind, cluster/TLS/io_uring setup succeeds, and signal handlers are installed.
- `rs/moq-relay/src/internal.rs:195-206` mounts `/metrics`, `/health`, `/ready`, `/nodes`, `/sessions`, and `/sessions/revalidate` behind `InternalAcceptor` (`Origin` refusal and local `Host`/authority enforcement).
- `rs/moq-relay/src/session.rs:576-610` defines `moq_relay::session::View`, which already includes `id`, `node`, `transport`, `remote`, `local`, `server_name`, `alpn`, `path`, `role`, `tls`, `identity`, `started`, `closed`, and `stats`, but omits `version` (negotiated MoQ/link protocol from `session.protocol()` at `rs/moq-relay/src/connection/session.rs:31`) and `peer_implementation` (already stored on `entry.request.implementation` via `request_for` at `rs/moq-relay/src/auth.rs:1532`, `request_for_link`, and `request_for_setup`, but not projected in `View::from_session`).

Settled additive design:

- **Shared `Listeners` snapshot (`rs/moq-relay/src/relay.rs`, `rs/moq-relay/src/internal.rs`)**:
  - Define a `#[non_exhaustive]` serializable `Listeners` struct (`#[serde_with::skip_serializing_none]`, snake_case matching `/sessions` and `/nodes` JSON conventions):
    - `quic: Option<SocketAddr>`
    - `http: Option<SocketAddr>`
    - `https: Option<SocketAddr>`
    - `internal: Option<SocketAddr>`
    - `cluster: Option<SocketAddr>`
    - `tcp: Option<SocketAddr>` (plain TCP qmux listener when `listen.tcp.tls != Some(true)`)
    - `tls: Option<SocketAddr>` (TLS-over-TCP qmux listener when `listen.tcp.tls == Some(true)`)
    - `unix: Option<PathBuf>` (Unix socket path when `listen.unix.bind` is configured)
  - Unconfigured listeners are omitted from JSON rather than serialized as `null`.
  - Expose `pub fn listeners(&self) -> Listeners` on `Relay` so Rust embedders inspect the exact same resolved `:0` addresses.

- **Atomic readiness file (`--ready-file` / `MOQ_READY_FILE` / `ready_file`, `rs/moq-relay/src/config.rs`, `rs/moq-relay/src/relay.rs`)**:
  - Add `pub ready_file: Option<PathBuf>` to `moq_relay::Config` (`#[usage(help_heading = "Tuning", long = "ready-file", env = "MOQ_READY_FILE", setting = "ready_file", value_hint = usage_rs::ValueHint::FilePath)]`, `#[serde(default, skip_serializing_if = "Option::is_none")]`).
  - Validate up front during `Relay::load` (before serving) that the parent directory exists and that an existing path is a regular file (refusing directories, FIFOs, or devices).
  - Stage the readiness JSON file atomically without adding a fallible write after `handoff.steer_here()`, signal handler installation, or `uring.serve()` (`rs/moq-relay/src/relay.rs:869-905`): create, write, and sync (where supported) the temporary file in the target's parent directory behind a cleanup drop guard *before* `handoff.steer_here()` and signal handlers so a full disk or permission error fails startup cleanly before any handshakes are steered or handlers installed, then perform only the atomic same-directory `rename` right before `ready.send_replace(Startup::Serving)` and `sd_notify::Ready` (`rs/moq-relay/src/relay.rs:902-910`). If staging fails before `steer_here()`, `Relay::run_inner` returns `Err(...)` and the drop guard removes the temp file; if the final `rename` fails, log and return `Err(...)` without claiming ready so a relay never reports ready with an unwritten ready file, and never leave a partial file at the target path.
  - Readiness JSON shape (`ReadyFile`, `#[non_exhaustive]`, `#[serde_with::skip_serializing_none]`):
    ```json
    {
      "version": 1,
      "pid": 12345,
      "listeners": {
        "quic": "127.0.0.1:41234",
        "http": "127.0.0.1:41235",
        "internal": "127.0.0.1:41237"
      }
    }
    ```
  - Contains no credentials, tokens, or peer IPs (only schema `version`, process `pid`, and this relay's bound `listeners`). Consumers ignore unknown fields.
  - Do not unlink `--ready-file` on shutdown so zero-downtime handoff replacements sharing the same path via atomic rename are never clobbered by the exiting old relay. Document that harnesses reusing one `--ready-file` path across restarts must remove any stale file before spawning or verify `pid` matches the newly spawned child before reading its ports.

- **Internal HTTP `GET /listeners` (`rs/moq-relay/src/internal.rs`, `rs/moq-relay/src/relay.rs`)**:
  - Pass the bound `Listeners` snapshot into `Internal` (`with_bound_listeners(listeners: Listeners)` or stored on `InternalState` once `web`, `server`, `peers`, and `internal` have bound in `Relay::load`, including `internal.addr()`).
  - Mount `GET /listeners` in `Internal::routes()` (`rs/moq-relay/src/internal.rs:195-206`), returning `200 OK` JSON `{ "version": 1, "listeners": { ... } }` (matching `--ready-file`'s `listeners` object) behind `InternalAcceptor`'s `Origin` and `Host` checks.

- **Complete peer/ALPN/protocol/implementation metadata on `GET /sessions` (`rs/moq-relay/src/session.rs`, `rs/moq-relay/src/session/activity.rs`)**:
  - Preserve every existing `moq_relay::session::View` field (`id`, `node`, `transport`, `remote`, `local`, `server_name`, `alpn`, `path`, `role`, `tls`, `identity`, `started`, `closed`, `stats`) and keep `query` and `token` strictly excluded. Note that `transport` (`"webtransport"`, `"quic"`, `"websocket"`, `"tcp"`, `"tls"`, `"unix"`) already identifies HTTP/3 WebTransport (`alpn=h3` on TLS), while `alpn` carries `Link::alpn` (TLS ALPN on raw QUIC and `tls://`, negotiated subprotocol on WebTransport and WebSocket; omitted when `None`).
  - Add two strictly additive optional fields to `moq_relay::session::View` (`#[non_exhaustive]`, `#[serde_with::skip_serializing_none]`):
    - `pub version: Option<String>`: negotiated protocol string from `session.protocol()` (e.g. `"moq-lite-07"`, `"moq-transport-14"`, `"kixel-00-wip"`), captured on `Entry` in `Registration::established` (`rs/moq-relay/src/session/activity.rs:305`) so it remains present while established and after close (omitted only before SETUP completes).
    - `pub peer_implementation: Option<String>`: projected from `entry.request.implementation` in `View::from_session` (`rs/moq-relay/src/session.rs:612`), omitted when the peer advertised none.
  - Keep `Filter` focused on existing auth-request query parameters (no new filter fields required here) and keep `View::stats` cleanly composable with [report-congestion-controller.md](/quest/0.24/report-congestion-controller.md) (`congestion_control`) and [relay-stall-failover-and-nodes-observability.md](/quest/0.24/relay-stall-failover-and-nodes-observability.md) (`/nodes` `last_error`).

- **Tests and docs**:
  - Add unit and integration tests in `rs/moq-relay` covering:
    - `--ready-file` atomic creation with `:0` ephemeral binds across QUIC, HTTP/HTTPS, internal, cluster, and TCP/Unix listeners (valid JSON on first appearance, no leftover temp file, no file written on startup failure, refusal of directory/non-regular target, and safe replacement across restart without unlinking on shutdown).
    - `GET /listeners` returning all configured bound listener addresses (including its own ephemeral `:0` internal port), omitting unconfigured listeners, and enforcing `Origin`/authority rejection.
    - `GET /sessions` returning `transport`, `alpn`, `remote`, `version`, and `peer_implementation` across raw QUIC, WebTransport, and WebSocket sessions (with `query`/`token` still excluded and `version` omitted before establishment).
  - Update `doc/bin/relay/http.md` and `doc/bin/relay/config.md` for `--ready-file` / `ready_file`, `GET /listeners`, and the new `GET /sessions` fields.
  - Run `just rs fast moq-relay`, `just api-diff --deny` (once `version.json` is in `additive`), and `quest gate just ci`.

Public API: additive moq-relay CLI flag and internal HTTP JSON fields/route, plus additive Rust APIs (`moq_relay::{Config::ready_file, Listeners, ReadyFile, Relay::listeners, session::View::{version, peer_implementation}}`). Wire: none.

## Related

- [#14879](https://github.com/moq-dev/moq/issues/14879) - parent telemetry issue (owned for closing by `cli-metrics-lifecycle-telemetry.md`)
- [Emit typed lifecycle and encoder telemetry in moq --metrics](/quest/0.23.x/cli-metrics-lifecycle-telemetry.md) - sibling quest covering `moq --metrics` CLI lifecycle and encoder telemetry
- [Report active QUIC congestion controller in session stats and CLI metrics](/quest/0.24/report-congestion-controller.md) - adds `stats.congestion_control` on relay `/sessions`
- [Expose cache-eviction, route-failover, preemption, and /nodes error telemetry](/quest/0.24/relay-stall-failover-and-nodes-observability.md) - adds `/metrics` stall/failover counters and `/nodes` `last_error`
