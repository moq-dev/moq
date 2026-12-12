# [S] Polish wire, transport, qmux config, and HLS escaping edge cases

## Goal

`moq-tokio` exposes stream TLS certificates and rejects WebTransport requests gracefully, `qmux`'s
`ws.rs` docs are current, and `moq-hls`
sanitizes playlist query strings.

## Plan

Decided 2026-11-21 (maintainer, /quest-plan of the exhaustive pre-cut
full-codebase audit): ✅ collect these real low-severity Rust wire, transport,
draft, and HLS bugs into a compact `m3` area quest (rejected: dropping low-
severity bugs).

1. **`rs/moq-tokio/src/server.rs:422,505-511` &
   `rs/moq-tokio/src/quic/web/server.rs:48-55`**: fall back to
   `self.tls_stream` in `Server::certificates()` when QUIC TLS is absent, and
   wait gracefully on stream finish in `Request::reject` instead of abruptly
   dropping the connection.
2. **`rs/qmux/src/ws.rs:222,396`**: fix stale `with_session_config` doc
   comments in `ws.rs` (rate caps are refused consistently since
   [moq-dev/moq#10684](https://github.com/moq-dev/moq/pull/10684)).
3. **`rs/moq-hls/src/export/playlist.rs:66-118`**: sanitize newlines/control
   characters in `query` in `render_media` (DASH `mpd.rs` escaping dropped
   2026-12-10 per [delete-hls-dash](/quest/0.23/delete-hls-dash.md)).

Public API: none. Wire: none.
Add unit tests for each fix.
