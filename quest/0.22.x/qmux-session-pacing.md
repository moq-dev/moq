# [M] Bidirectional rate pacing inside qmux::Session for TLS, TCP, and WebSocket

## Goal

`qmux::Session` enforces bidirectional send/receive bitrate caps and live grant updates across `tls://`, `tcp://`, and WebSocket connections, `moq-relay` exposes it via `Request::pacer()` and retires its separate WebSocket `Paced` wrapper while continuing to refuse capped grants when no pacer is available, verified by native `tls://`, `tcp://`, WebSocket, and uncapped tests.

## Plan

Decided 2026-12-17 (maintainer, `/quest-import` of [moq-dev/moq#12304](https://github.com/moq-dev/moq/issues/12304)): ✅ implement bidirectional send/receive rate pacing and live grant updates inside `qmux::Session` (exempt from the `0.22` additive freeze in `version.json`), unifying `tls://`, `tcp://`, and WebSocket pacing in one layer and letting `moq-relay` retire its separate WebSocket `Paced` IO wrapper (rejected: shared `Paced` IO wrapper in `moq-tokio`, Close).

Today `rs/moq-relay/src/incoming.rs:121` builds a Tokio pacer only from `moq_tokio::server::Request::quic_limits()`, which returns `None` for QMux (`rs/moq-tokio/src/server.rs:1486`), while WebSocket wraps the upgraded stream separately in `rs/moq-relay/src/websocket/pace.rs`. As a result, native `tls://` and `tcp://` QMux publishers/subscribers cannot use bitrate-capped grants.

Implementation guidance:
- **`rs/qmux`**:
  - Add bidirectional send and receive bitrate pacing with live cap updates inside `qmux::Session` / driver, charging bytes before buffering whole messages and avoiding minting a fresh burst on grant refresh (preserving the semantics currently in `rs/moq-relay/src/websocket/pace.rs`, including TCP `SO_SNDBUF` sizing where a backing `TcpStream` is present).
  - Expose a cloneable pacing handle from `qmux::Session` so callers can apply initial caps and live updates across `tls://`, `tcp://`, and WebSocket transports alike.
- **`rs/moq-tokio` and `rs/moq-relay`**:
  - Expose the QMux session's pacing handle additively on `moq_tokio::server::Request` (preserving `just api-diff --deny` on `moq-tokio` and `moq-relay`; `qmux` itself is exempt in `version.json`).
  - Wire `Request::pacer()` in `rs/moq-relay/src/incoming.rs` and `rs/moq-relay/src/websocket.rs` to use the unified `qmux::Session` pacer for `tls://`, `tcp://`, and WebSocket connections, handling initial caps, in-band revalidation, and effective-grant changes in both directions.
  - Delete `rs/moq-relay/src/websocket/pace.rs` and migrate its unit tests to `rs/qmux`.
  - Preserve the invariant in `rs/moq-relay/src/auth.rs` that capped grants are refused whenever no pacer is available.
- **Verification**:
  - Add tests exercising bidirectional bitrate-capped grants, live grant updates/revalidations, and uncapped sessions over native `tls://`, `tcp://`, and WebSocket connections, plus verify capped grants without a pacer still fail closed.

Public API: `qmux` session pacing API (`qmux` is exempt from `0.22` freeze in `version.json`); additive handle accessor on `moq-tokio::server::Request`. Wire: none.

## Closes

- [#12304](https://github.com/moq-dev/moq/issues/12304)
