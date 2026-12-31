# [S] Expose HTTP/1.1 WebSocket upgrade and subprotocol handshake in moq-tokio

## Goal

Expose a narrow, framework-agnostic HTTP/1.1 WebSocket upgrade and QMux/MoQ subprotocol negotiation helper in `moq_tokio::websocket` over `http` v1 crate types only, and migrate `rs/moq-relay/src/websocket.rs` and `moq_tokio::websocket::Listener` onto it so every embedded HTTP server shares one canonical upgrade implementation and `moq-relay` drops its duplicate upgrade logic and direct production `tokio-tungstenite` dependency.

Non-goals: pulling `axum`, `hyper`, `tower`, or `tungstenite` types into `moq-tokio`'s public API; replacing `tungstenite` with a sans-IO RFC 6455 framer (tracked separately in [ws-sansio-framer.md](/quest/0.24/stream-transports/ws-sansio-framer.md)); changing WebSocket/QMux wire formats; or editing `moq-dev/studio` in this repository (removing `moq-studio`'s copy is a cross-repo follow-up issue once `moq-tokio` ships this API).

## Plan

Decided 2026-12-30 (maintainer, `/quest-import` [#15068](https://github.com/moq-dev/moq/issues/15068)): ✅ plan `[S]` in `quest/0.23.x/tokio-ws-http1-upgrade.md` to expose a framework-agnostic `http`-crate-level `Upgrade`/`Handshake` helper in `moq_tokio::websocket` (promoting `http` v1 from `_test`-only into `moq-tokio`'s public semver surface, with no `axum`/`hyper`/`tungstenite` in public API) and migrate `rs/moq-relay/src/websocket.rs` plus `moq_tokio::websocket::Listener` onto it, deleting `moq-relay`'s ~170-line duplicate and its production `tokio-tungstenite` dep (rejected: landing in the `0.23` breaking cut; keeping three drifting upgrade copies across `moq-tokio`, `moq-relay`, and `moq-dev/studio`).

### Traced baseline

- **Three drifting copies today**:
  1. `rs/moq-tokio/src/websocket.rs:747-990`: `Listener::accept_pending` (`:822-896`), `select_subprotocol` (`:944-949`), `request_url` (`:955-968`), and `supported_subprotocols` (`:971-990`). Preserves `uri.scheme_str().unwrap_or("ws")` in `request_url` (`:964`), gates bare `qmux` fallback with `alpns.iter().any(|alpn| !LINKS.contains(alpn))` (`:986`) so link-only ALPN sets do not advertise bare `qmux`, and imports `http` indirectly through `tokio_tungstenite::tungstenite::http` (`:54`) even though `http = "1"` is already a direct dependency (`rs/moq-tokio/Cargo.toml:71`).
  2. `rs/moq-relay/src/websocket.rs:6, 35-84, 90-142, 235-277`: `serve_ws` (`:35-84`), `request_url` (`:90-101`), `upgrade_key` (`:104-127`), `switching_protocols` (`:130-142`), `negotiate_subprotocol` (`:235-244`), `select_subprotocol` (`:247-254`), and `supported_subprotocols` (`:258-277`). Already differs from `moq-tokio`: hardcodes `"ws://"` in `request_url` (`:99`), unconditionally appends bare `qmux` versions even when `versions` is empty and `links` is true (`:273-275`), skips RFC 6455 key/duplicate-header validation in `upgrade_key`, and pulls `tokio-tungstenite` into `moq-relay`'s `[dependencies]` and `web` feature (`rs/moq-relay/Cargo.toml:51, 101`) solely for `tungstenite::handshake::derive_accept_key` (`rs/moq-relay/src/websocket.rs:6, 140`; the remaining `tokio_tungstenite` uses in `rs/moq-relay/src/web.rs:1905, 3357, 3849` are inside `#[cfg(test)]`).
  3. [moq-dev/studio#614](https://github.com/moq-dev/studio/pull/614) (`rs/moq-studio/src/api.rs:274-441`): a third ~170-line hand-rolled copy omitting `LINKS` handling.
  - Note: all three copies already select subprotocols in server preference order (`supported.iter().find(...)`).
- **Existing public boundaries in `moq-tokio`**:
  - `rs/moq-tokio/src/lib.rs:58` enforces `#![warn(missing_docs)]`.
  - `rs/moq-tokio/Cargo.toml:71` already depends on `http = "1"` (and `:100` on `tokio-tungstenite`), while `http` types were previously exposed publicly only under `#[cfg(feature = "_test")]` in `quic::web` (`rs/moq-tokio/src/quic.rs:51-60`).
  - `rs/moq-tokio/src/websocket.rs:151-260` already exposes `Options`, `SocketStats`, `accept(io, options)`, and `Setup::{read, read_peer}`. On `main` today, `read_peer` (`:248-252`) and `LINKS` (`rs/moq-tokio/src/transport.rs:4-7`) are gated behind `#[cfg(feature = "_kixel")]`, which [retire-private-cross-crate-features.md](/quest/0.23/retire-private-cross-crate-features.md) retires in `0.23` (promoting the Kixel link API to normal public semver API and forbidding cross-crate `_` features) before `0.23.x` starts.

### Approach

1. **Design a narrow, `http`-only upgrade helper in `rs/moq-tokio/src/websocket.rs`**:
   - Switch `rs/moq-tokio/src/websocket.rs:54` to import `http` directly from the `http = "1"` dependency (`rs/moq-tokio/Cargo.toml:71`) instead of `tungstenite::http`, and keep `derive_accept_key` completely private inside `moq-tokio` so [ws-sansio-framer.md](/quest/0.24/stream-transports/ws-sansio-framer.md) can delete `tungstenite` later without any API break.
   - Keep `hyper::upgrade::OnUpgrade` checks, body/connection ownership, and `moq_tokio::websocket::accept(io, options)` on the caller side.
   - Expose a small typed HTTP/1.1 handshake API (fully documented under `#![warn(missing_docs)]`) taking canonical `&moq_net::Versions` (avoiding arbitrary caller-supplied ALPN lists with undefined ordering) plus a link toggle (e.g. `.with_links(bool)`) against the post-`0.23` public Kixel API with no `_kixel` feature gate (matching `Setup::read_peer` after [retire-private-cross-crate-features.md](/quest/0.23/retire-private-cross-crate-features.md)). Accept request metadata via `http` types so Axum callers with `OriginalUri` (which preserves nested router prefixes that `request.uri()` strips in `rs/moq-relay/src/websocket.rs:36, 64`) and Hyper/Tower callers can both call it without cloning bodies or pulling in framework types (e.g. `Handshake::new(&versions)` / `.with_links(bool)` + `.upgrade(method, version, uri, headers)` or accepting `&http::request::Parts` with an optional URI override).
   - Return a structured distinction so callers never conflate plain HTTP traffic with broken upgrades:
     - **Not a WebSocket upgrade** (e.g. plain `GET /` without `Upgrade: websocket` / `Connection: upgrade`, non-`GET`, or non-`HTTP/1.1` without upgrade intent): allows `moq-relay` to serve `landing_response()` unchanged.
     - **Malformed upgrade or no common subprotocol** (structured rejection / `400 Bad Request` without building a 101 response): covers bad or duplicate `Sec-WebSocket-Version` (must be single `"13"`), missing, duplicate, or invalid `Sec-WebSocket-Key` (RFC 6455 requires a single base64-encoded 16-byte nonce), missing or malformed `Host`/authority smuggling (`@`, `/`, `?`, `#`, userinfo, fragments, non-`/` path), or zero overlap with supported QMux/MoQ subprotocols (including empty `Sec-WebSocket-Protocol` and unsupported drafts, with no silent fallback).
     - **Accepted upgrade (`Upgrade` / `Handshake`)**: exposes the validated `url: Url`, the negotiated `protocol: &str` (ready for `Options.link.alpn`), and a builder method constructing the `101 Switching Protocols` `http::Response<B>` (with `Connection: upgrade`, `Upgrade: websocket`, `Sec-WebSocket-Accept`, and `Sec-WebSocket-Protocol`) for any caller body `B`.
2. **Unify `moq-tokio::websocket::Listener` and `moq-relay` onto the single core**:
   - Have `websocket::Listener` (`rs/moq-tokio/src/websocket.rs:822-990`) share the exact same canonical `supported_subprotocols`, `select_subprotocol`, and `request_url` implementation (preserving `Listener::with_protocols` for custom ALPN lists without duplicating selection or URL validation rules).
   - Migrate `rs/moq-relay/src/websocket.rs` onto the new `moq_tokio::websocket` helper: keep `hyper::upgrade::OnUpgrade` check and `landing_response()` fallback in `serve_ws`, delete `request_url`, `upgrade_key`, `switching_protocols`, `negotiate_subprotocol`, `select_subprotocol`, and `supported_subprotocols` (`:90-142, 235-277`), and drop `use tokio_tungstenite::tungstenite;` (`:6`).
   - Remove `dep:tokio-tungstenite` from `moq-relay`'s `web` feature and `[dependencies]` (`rs/moq-relay/Cargo.toml:51, 101`), moving `tokio-tungstenite` to `[dev-dependencies]` for `rs/moq-relay/src/web.rs`'s existing WebSocket client unit tests (`:1905, 3357, 3849`).
3. **Tests and verification**:
   - Add table-driven unit tests in `rs/moq-tokio/src/websocket.rs` covering:
     - `Connection` / `Upgrade` header casing, whitespace, multi-header splitting, and token ordering;
     - plain non-upgrade requests returning the "not a WebSocket upgrade" variant;
     - duplicate or malformed `Sec-WebSocket-Key` / `Sec-WebSocket-Version` headers rejected as `400`;
     - `Host` and URI authority smuggling (`@`, `/`, `?`, `#`, empty host, relative path) rejected as `400`, plus `ws`/`wss` scheme and query-string preservation;
     - `LINKS` enabled vs disabled (including bare `qmux` omission for link-only ALPN sets and `LINKS` precedence ahead of MoQ);
     - `qmux-00` exclusion on IETF drafts (`!version.is_lite()`) and `LINKS`, canonical server preference ordering across every supported `moq_net::Versions` set, and negative tests proving unsupported drafts or empty `Sec-WebSocket-Protocol` fail with no silent fallback;
     - parity fixture comparing the new helper's selected subprotocol, URL, and `101` headers against `websocket::Listener::accept_pending`.
   - Keep `rs/moq-relay/src/websocket.rs` and `rs/moq-relay/src/web.rs` tests passing (including plain HTTP landing page vs WebSocket upgrade vs `400` rejections).
   - File a cross-repo follow-up issue in `moq-dev/studio` referencing this PR and `moq-dev/studio#614` to delete `rs/moq-studio/src/api.rs:274-441` once `moq-tokio` ships this API.
   - Validate with `cargo test -p moq-tokio -p moq-relay`, `just check`, `just ci`, and `just api-diff --deny --changed=origin/main` (once `0.23.x` is in `phase = "additive"`).

Public API: strictly additive in `0.23.x` (new HTTP/1.1 WebSocket upgrade/handshake helper in `moq_tokio::websocket` using `http` v1 crate types only, promoting `http = "1"` from `_test`-only into `moq-tokio`'s public semver surface, with its link toggle on the post-`0.23` public Kixel API and no `_kixel` feature gate; no `axum`, `hyper`, `tower`, or `tungstenite` types exposed; `just api-diff --deny` passes). Wire: none.

## Closes

- [#15068](https://github.com/moq-dev/moq/issues/15068)

## Related

- [Retire private features that cross crate boundaries](/quest/0.23/retire-private-cross-crate-features.md) - removes `moq-tokio/_kixel` and promotes Kixel link APIs to normal public semver API in `0.23` ahead of `0.23.x`
- [Replace tungstenite with a sans-IO RFC 6455 framer in qmux](/quest/0.24/stream-transports/ws-sansio-framer.md) - hides `derive_accept_key` inside `moq-tokio` so `tungstenite` can be removed later with no public API change
- [moq-dev/studio#614](https://github.com/moq-dev/studio/pull/614) - downstream Axum embedder (`rs/moq-studio/src/api.rs:274-441`) whose hand-rolled copy motivated `#15068` and gets deleted in a cross-repo follow-up
