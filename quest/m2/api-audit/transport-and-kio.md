# [M] Trim moq-tokio, moq-quic, qmux, and kio API leaks and renames

## Goal

`moq-tokio`, `moq-quic`, `qmux`, and `kio` stop exposing leaked internals, sentinel-zero timeouts, misleading `*Weak` names, and inconsistent module/method shapes before `0.22.0` (while `moq-tokio`'s binary scaffolding split waits for `m3`).

## Plan

Decided 2026-11-28 (maintainer, `/quest-plan` of the pre-`0.22.0` API audit):

- ✅ Trim leaks, sentinel-zero timeouts, and renames in `m2`, and defer splitting `moq-tokio`'s binary scaffolding (`cli`, `jemalloc`, `panic`, `watch`, `secret`) to [moq-tokio-bin-split](/quest/m3/moq-tokio-bin-split.md) in `m3` (rejected: splitting `moq-tokio` in `m2`; Drop).

Changes:

1. **Remove sentinel-zero timeouts:**
   - `rs/moq-tokio/src/{connect,listen,websocket,quic}.rs`: replace `Option<cli::Duration>` zero-means-off/default with `Option<cli::Bound>` (matching `Backoff::max` and `Backoff::timeout`).
   - `rs/moq-quic/src/config/transport/mod.rs`: reject `ping_interval: Some(Duration::ZERO)` instead of silently treating it as default.
   - `rs/qmux/src/config.rs`: reject `handshake_timeout: Some(Duration::ZERO)` to match `idle_timeout`, `rtt_interval`, and `js/qmux`.
2. **`moq-tokio` leak and ergonomics fixes:**
   - Make `mdns::ct_eq` (`rs/moq-tokio/src/mdns.rs`) private.
   - Stop leaking `qmux::SharedSocketStats` and `tokio_tungstenite::WebSocketStream` in `rs/moq-tokio/src/websocket.rs` public signatures (`Options`, `Driver`).
   - Make `server::Request::reject` (`rs/moq-tokio/src/server.rs`) synchronous (it does no `.await`) and update the stale `Request::token()` doc comment claiming moq-lite returns `None`.
   - Accept `impl Into<moq_net::origin::Cost>` in `Client::with_cost` (`rs/moq-tokio/src/client.rs`), matching `moq_net::Client::with_cost`.
3. **`qmux` cleanup:**
   - Rename `qmux::uds` (`rs/qmux/src/lib.rs`) to `qmux::unix` (matching `moq_tokio::unix`).
   - Give `qmux::tls::Server` (`rs/qmux/src/tls.rs`) symmetric `with_protocol` / `with_protocols` matching `tls::Client`.
   - Deduplicate `qmux::Error::Closed` vs `Error::ConnectionClosed` (`rs/qmux/src/error.rs`).
   - Hide `qmux::tcp::adopt` if it is only internal plumbing, and validate `js/qmux` `SendStream.resetAt` against `bytesWritten` instead of racy `bytesSent`.
4. **`kio` cleanup (before `kio` `0.7.0` cut):**
   - Rename `ProducerWeak` / `ConsumerWeak` (`rs/kio/src/weak.rs`) while preserving their strong state retention (`Arc<Channel<T>>`, required so lazy tracks can read terminal `NotFound` after a temporary request drops); keep `kio::Weak` for links that do not retain state, and align upgrade/produce verb naming.
   - Change `Producer::close(&self)` (`rs/kio/src/producer.rs`) to return `Result<(), Closed>` (or `bool`) instead of a live mutex read guard `Ref<'_, T>`.
   - Unify `Lock::is_clone` / `Shared::same_channel` / `Queue::same_channel` naming.
   - Align `kio::clock::Installed` naming/scoping and `clock::origin()` with `@moq/clock`, and reconcile `Instant::duration_since` / `Sub` saturation behavior with its doc comment.

Public API: breaking in `moq-tokio`, `moq-quic`, `qmux`, `@moq/qmux`, and `kio`. Wire: none.

## Related

- [Split moq-tokio binary scaffolding into an internal crate](/quest/m3/moq-tokio-bin-split.md) - deferred binary-module split
- [Polish wire, transport, qmux config, and HLS escaping edge cases](/quest/m3/wire-and-transport-polish.md) - owns `qmux::Config` rate-cap validation and `ws.rs` doc fixes
