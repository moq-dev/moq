# [S] Polish protocol-gateway embedder seams in moq-srt, moq-rtmp, and moq-hls

## Goal

Eliminate the repetitive glue embedders write around `moq-srt`, `moq-rtmp`, and `moq-hls` by adding unified `Request::reject` and `Request::handshake_encryption` to `moq-srt`, adding `Request::handshake_tcp` (auto-configuring TCP keepalive/nodelay) and `Request::reject` to `moq-rtmp`, and exporting `IDLE_GRACE` and `PACKAGING_VERSION` from `moq-hls`.

Non-goals: changing any wire format or HTTP route schema, removing deprecated `moq-srt` `handshake` / `Program` APIs (those stay until `0.23`, see [srt-drop-deprecated-program.md](/quest/0.23/srt-drop-deprecated-program.md)), or changing `moq-hls` spawning behavior (covered by [hls-server-no-tokio-spawn.md](/quest/0.23/hls-server-no-tokio-spawn.md)).

## Plan

Decided 2026-12-25 (maintainer, `/quest-plan`):
- ✅ Land all three protocol-gateway embedder improvements (`moq-srt`, `moq-rtmp`, `moq-hls`) together in `0.22.x` as a sibling quest to [Add moq_auth::guard for non-MoQ gateway admission and lease lifecycle](/quest/0.22.x/auth-gateway-guard.md) (rejected: `moq_auth::guard` only; gateway polish only).

Verified state on `main` (`7ae570519b`):
- `rs/moq-srt/src/server.rs:385, 440-465, 506, 531, 630, 653`: `Request` (`Publish(Publish) | Play(Play)`) exposes `resource()`, `stream_id()`, and `peer()`, while both `Publish(Pending)` and `Play(Pending)` duplicate `handshake_encryption` and `reject`; embedders handling direction-agnostic admission (`moq-dev/moq.pro`'s `rs/edge/src/srt.rs`) currently invent a private `trait Pending` / `Caller` wrapper to dispatch `reject` and `handshake_encryption`.
- `rs/moq-rtmp/src/server.rs:264-279, 329-336, 480-493, 525-527, 919, 1308`:
  - `Request::handshake(stream, peer)` takes a generic `S: Stream` and warns in its doc comment that callers passing a `TcpStream` must remember to call `configure_socket(&stream, peer)` manually (otherwise silent play sessions leak forever without TCP keepalive). Likewise `Request` exposes `app()`, `stream_key()`, `tc_url()`, and `peer()`, but only `Publish` and `Play` expose `reject(reason)`.
  - `Server::with_tls(Tls)` takes an `Arc<rustls::ServerConfig>`, which already supports hot certificate and ACME reloading via `moq_tokio::tls::Listen::server_config`'s dynamic `ResolvesServerCert` (`rs/moq-crypto/src/tls/mod.rs:1360-1369`), so no second TLS watch/reload API is needed on `moq_rtmp::Server`. Embedders that own their own TCP accept loop for per-IP handshake rate-limiting (`moq-dev/moq.pro`'s `rs/edge/src/rtmp/mod.rs:137-155`) call `Request::handshake` directly and only need `Request::handshake_tcp` + `Request::reject`.
- `rs/moq-hls/src/server/mod.rs:119`: `const IDLE_GRACE: Duration = Duration::from_secs(30);` is crate-private (`moq-dev/moq.pro` duplicates the constant for retention/cache math), and `moq-hls` exports no packaging-version identifier (forcing `moq-dev/moq.pro`'s `rs/edge/src/hls.rs:84, 1638-1692` to maintain a downstream `PACKAGING` digest sentinel to detect when `moq-hls` packaging bytes change).

Implementation guidance:
- **`moq-srt` (`rs/moq-srt/src/server.rs`)**:
  - Add `pub async fn reject(self, reason: Reject) -> Result<()>` on `Request`, dispatching to `Publish::reject` / `Play::reject`.
  - Add an additive `Connected` (or `Handshaken`) enum (`Publish(Published) | Play(Played)`) and `pub async fn handshake_encryption(self, encryption: Option<&Encryption>) -> Result<Connected>` on `Request` (sharing the underlying `Pending::accept` path cleanly).
  - Keep existing `Publish::{reject, handshake_encryption}` and `Play::{reject, handshake_encryption}` untouched so `0.22.x` callers stay unaffected.
- **`moq-rtmp` (`rs/moq-rtmp/src/server.rs`)**:
  - Add `pub async fn handshake_tcp(stream: TcpStream, peer: SocketAddr) -> Result<Option<Request<TcpStream>>>` that calls `configure_socket(&stream, peer)` before `Request::handshake(stream, peer)` so bring-your-own-listener callers cannot forget TCP keepalive / `TCP_NODELAY`.
  - Add `pub async fn reject(self, reason: &str) -> Result<()>` on `Request<S>`, forwarding to `Publish::reject` / `Play::reject`.
  - Clarify in `Server::with_tls` docs that `moq_tokio::tls::Listen::server_config(vec![])` already hot-reloads certificates and ACME certs through its resolver (do not add a redundant `with_tls_watch` API).
- **`moq-hls` (`rs/moq-hls/src/server/mod.rs`, `rs/moq-hls/src/lib.rs`)**:
  - Export `pub const IDLE_GRACE: Duration` from `moq_hls::server` (re-using the existing line 119 constant).
  - Export `pub const PACKAGING_VERSION: &str` (or `u32`, choosing what works cleanly in HTTP headers and query parameters, with a doc comment and a golden digest test inside `rs/moq-hls/` that fails whenever packaged init/segment/playlist bytes change, reminding contributors to bump `PACKAGING_VERSION`).
- **Tests & verification**:
  - Add unit/integration tests for `moq_srt::server::Request::{reject, handshake_encryption}`, `moq_rtmp::server::Request::{handshake_tcp, reject}`, and `moq_hls::PACKAGING_VERSION` golden digest + `IDLE_GRACE` visibility.
  - Run `just api-diff --deny` and `just check`.
- **Downstream follow-ups**:
  - Once released, `moq-dev/moq.pro` (`rs/edge/src/{srt.rs,rtmp/mod.rs,hls.rs}`) and `kixel-ai/kixel.ai` (`rs/kixel/src/rtmp.rs`) can delete their `trait Pending`/`Caller` wrapper, manual `configure_socket` + direction-split `reject` boilerplate, duplicated `IDLE_GRACE`, and downstream `PACKAGING` digest check.

Public API: additive (`moq_srt::server::{Request::reject, Request::handshake_encryption, Connected}`, `moq_rtmp::server::{Request::handshake_tcp, Request::reject}`, `moq_hls::{PACKAGING_VERSION, server::IDLE_GRACE}`). Wire: none.

## Related

- [Add moq_auth::guard for non-MoQ gateway admission and lease lifecycle](/quest/0.22.x/auth-gateway-guard.md) - companion `0.22.x` gateway admission guard
- [Drop deprecated Program API in moq-srt](/quest/0.23/srt-drop-deprecated-program.md) - `0.23` `moq-srt` cleanup
- [Stop spawning inside moq-hls Server](/quest/0.23/hls-server-no-tokio-spawn.md) - `0.23` `moq-hls` runtime cleanup
- [Include content hash in HLS URLs](/quest/0.23/hls-include-hash.md) - `0.23` HLS URL versioning
