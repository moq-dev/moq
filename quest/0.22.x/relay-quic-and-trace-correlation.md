# [S] Correlate QUIC ODCIDs on qlog and driver spans and honor explicit RUST_LOG target overrides

## Goal

Fix three concrete QUIC and relay debugging gaps: make client and server `kuic` `qlog` `group_id` values match by using the client's Original Destination Connection ID (ODCID), attach an `info_span!("drive", cid = ...)` on both `moq-tokio` and `moq-uring` QUIC connection drivers (plus `peer` on `moq-relay` cluster remote spans), and allow explicit `RUST_LOG` target directives for `kuic::` and `moq_tokio::quic::driver` (such as `RUST_LOG=info,kuic::=debug`) to override `CAPS` in `moq-tokio::Log` while keeping every other `CAPS` ceiling (including `tungstenite` and `rustls`), broad-level caps, and `hides_camera_urls` unconditional.

Non-goals: adding W3C `traceparent`/`tracestate` forwarding to WebTransport/WebSocket admission, adding a new `QuicCid` type to `kixel-net` / `moq_net::session::Stats` / `moq_relay::session::View`, sweeping unrelated protocol gateways (`moq-rtmp`, `moq-webrtc`, `moq-rtsp`, `moq-hls`), adding OpenTelemetry dependencies, or changing wire formats.

## Plan

Decided 2026-12-26:
- Honor explicit `RUST_LOG` target directives for `kuic::` and `moq_tokio::quic::driver` only (e.g. `RUST_LOG=info,kuic::=debug,moq_tokio::quic::driver=debug`) above `CAPS` in `moq_tokio::Log`, while keeping `CAPS` hard-enforced on every other capped prefix (so `tungstenite=trace` cannot leak `?jwt=` URLs and `rustls=debug` stays capped per `rs/moq-tokio/src/log/test.rs:57-61`), on broad/default levels (`--log-level debug`, `RUST_LOG=debug`, `RUST_LOG=trace`), and on `hides_camera_urls`.
- Trim W3C `traceparent` WebTransport/WebSocket forwarding, `QuicCid` stats plumbing across `kixel-net`/`moq-net`/`moq-relay`, and the multi-gateway span sweep as unnecessary telemetry ceremony; keep only the concrete ODCID, driver/cluster span, and `RUST_LOG` override fixes.

Verified state on `main`:
- `rs/kuic/src/connection/qlog.rs:33` stamps every qlog event with `event.group_id = Some(orig_rem_cid.to_string())`, which is the peer's source CID (`rs/kuic/src/connection/mod.rs:224`): the server sets it from the client's `src_cid` (`rs/kuic/src/endpoint.rs:916`) and the client overwrites it on the server's first Initial (`rs/kuic/src/connection/receive.rs:887`). Client and server `group_id` values differ, and a client using a zero-length source CID (`rs/kuic/src/endpoint.rs:873`) produces an empty `group_id`. The client's ODCID (`initial_dst_cid` at `rs/kuic/src/connection/mod.rs:227` on the client; `incoming.token.orig_dst_cid` at `rs/kuic/src/endpoint.rs:878` on the server, surviving Retry) is identical on both ends and non-empty.
- `rs/moq-tokio/src/quic/driver/connection.rs:181` uses `debug_span!("drive", id = %conn.handle)` while `CAPS` holds `moq_tokio::quic::driver` at `INFO` (`rs/moq-tokio/src/log.rs:384-396`), so production `INFO`/`WARN` `kuic` logs carry no connection ID.
- `rs/moq-uring/src/quic/driver/connection.rs:459-490` enters no `tracing` span when driving a `kuic` connection, leaving `kuic` logs on Linux `io_uring` relays uncorrelated.
- `rs/moq-relay/src/cluster/remote.rs:297` enters `info_span!("conn", id)` without `peer = %target.key`, and `rs/moq-relay/src/cluster/{link.rs:168,dial.rs:585}` omit `peer` on retry/close warnings.
- `rs/moq-tokio/src/log.rs:135-167,369-396` (`CAPS`, tested at `rs/moq-tokio/src/log/test.rs:53-56`) hard-caps `kuic::` and `moq_tokio::quic::driver` at `INFO` even when an operator explicitly passes `RUST_LOG=info,kuic::=debug,moq_tokio::quic::driver=debug`.

Implementation:
1. **QUIC ODCID on `qlog` and driver spans (`rs/kuic`, `rs/moq-tokio`, `rs/moq-uring`, `rs/moq-relay`)**:
   - Preserve the client's ODCID (`orig_dst_cid`, from `initial_dst_cid` on the client and `incoming.token.orig_dst_cid` on the server so it survives Retry and stays non-empty even for zero-length client SCIDs) on `kuic::connection::Connection`, use it as `qlog` `event.group_id` in `rs/kuic/src/connection/qlog.rs`, and expose `pub fn orig_dst_cid(&self) -> ConnectionId`.
   - Construct `info_span!("drive", cid = %orig_dst_cid)` once at connection creation (never per packet) and enter it per driver poll in both `rs/moq-tokio/src/quic/driver/connection.rs:181` and `rs/moq-uring/src/quic/driver/connection.rs:459-490`, so default `INFO` logs attach `cid` to `kuic` warnings/errors without turning on packet-level `DEBUG`/`TRACE` logs.
   - Add `peer = %target.key` to `rs/moq-relay/src/cluster/remote.rs:297`'s `conn` span and to retry/close warnings in `rs/moq-relay/src/cluster/{link.rs:168,dial.rs:585}` (never logging cluster auth tokens or LAN credentials).
2. **Honor explicit `kuic::` / `moq_tokio::quic::driver` `RUST_LOG` overrides above `CAPS` (`rs/moq-tokio/src/log.rs`)**:
   - Adjust `caps()` / `Log::filter()` so `CAPS` remains enforced on default and broad levels (`--log-level debug`, `RUST_LOG=debug`, `RUST_LOG=trace`) and remains a hard ceiling on every other capped prefix (`tungstenite`, `rustls`, `h2`, `tokio`, `runtime`, `tracing::span*`, preserving `rs/moq-tokio/src/log/test.rs:57-61` and preventing `tungstenite=trace` from printing `?jwt=` WebSocket URLs), while honoring an operator's explicit target directive specifically naming `kuic::` or `moq_tokio::quic::driver`.
   - Keep `hides_camera_urls` (`retina::client` below `ERROR`) unconditionally enforced and non-overridable.

Verification:
- Unit and integration tests in `rs/kuic`, `rs/moq-tokio`, `rs/moq-uring`, and `rs/moq-relay` verifying:
  - Client and server `.sqlog`/`.qlog` `group_id` values match `orig_dst_cid()` across Retry handshakes and zero-length client SCIDs, and `kuic` warnings emitted at default `INFO` level carry `drive{cid=...}` on both Tokio and `io_uring`.
  - `rs/moq-tokio/src/log/test.rs` verifies `CAPS` still caps broad `debug`/`trace` levels, honors explicit `kuic::=debug` and `moq_tokio::quic::driver=debug` directives, keeps `tungstenite=trace` and `rustls=debug` capped at `INFO`, and still blocks `retina::client` below `ERROR` under `RUST_LOG=retina::client=trace`.
- Run `quest gate cargo test -p kuic -p moq-tokio -p moq-uring -p moq-relay` and `quest gate just api-diff --deny`.

Public API: additive (`orig_dst_cid` on `kuic::connection::Connection`). Wire: none.

## Related

- [Expose cache-eviction, route-failover, preemption, and /nodes error telemetry](/quest/0.22.x/relay-stall-failover-and-nodes-observability.md) - owns `moq-net` Lite control-plane span and field additions
- [Report active QUIC congestion controller in session stats and CLI metrics](/quest/0.22.x/report-congestion-controller.md) - threads active congestion controller into `/sessions` and CLI metrics
