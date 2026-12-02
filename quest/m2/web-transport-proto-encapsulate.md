# [S] Encapsulate web-transport-proto types in moq-tokio and moq-uring

## Goal

`moq-tokio`'s and `moq-uring`'s public `quic::web` APIs no longer expose `web_transport_proto` (`0.x`) types, so future `web-transport-proto` minor bumps are non-breaking patches for both crates.

Non-goals: dropping `http = "1"` (`http::StatusCode`, `http::HeaderMap`) or `url = "2"` (`url::Url`) from the public WebTransport API; changing the HTTP/3 or WebTransport wire behavior.

## Plan

Decided 2026-12-02 (maintainer, `/quest-import` of [moq-dev/moq#10281](https://github.com/moq-dev/moq/issues/10281)): ✅ land in `m2` before the `0.22.0` cut with matching owned `quic::web` request/response structs that keep `http::StatusCode` and `http::HeaderMap` (`http = "1"` is stable 1.x) while hiding all `web_transport_proto` types (`ConnectRequest`, `ConnectResponse`, `SettingsError`, `ConnectError`, `VarInt`) (rejected: replacing `http` types with `u16`/`Vec` headers; deferring past `0.22.0`).

Context:
- [moq-dev/moq#10131](https://github.com/moq-dev/moq/pull/10131) bumped `web-transport-proto` 0.6 to 0.7 (`ConnectResponse::OK` -> `ConnectResponse::new(StatusCode::OK)`), turning a routine dependency update into a breaking change for both crates.

Exposed sites to replace across both `rs/moq-tokio/src/quic/web/` and `rs/moq-uring/src/quic/web.rs` (plus `rs/moq-uring/src/quic/web/error.rs`):
- `Connecting` / `Connected` / `Request` / `Session`: replace `web_transport_proto::ConnectRequest`, `ConnectResponse`, and `VarInt` (`session_id`) with matching owned structs (carrying URL, `http::StatusCode`, `http::HeaderMap`, and subprotocol list/selection, with `#[non_exhaustive]` where appropriate) and remove `Deref<Target = web_transport_proto::ConnectRequest>` on `Request`.
- `HandshakeError` and `Error`: replace `Settings(web_transport_proto::SettingsError)` and `Connect(web_transport_proto::ConnectError)` (and public `From<web_transport_proto::*>` impls) with crate-owned variants that do not expose `web_transport_proto` types in the public API.
- Keep `moq-tokio::quic::web` and `moq-uring::quic::web` shapes identical, update callers (`moq-relay`, tests, benches, `MIGRATE.md`), and inspect public items and trait implementations in both crates' current rustdoc JSON (not just `just api-diff`, which compares compatibility against the published baseline) to verify no `web_transport_proto` type remains exposed.

Public API: breaking in `moq-tokio` and `moq-uring` (`quic::web` request, response, session ID, and handshake error types; PR title takes `!` and Impact carries the migration note). Wire: none.

## Closes

- [#10281](https://github.com/moq-dev/moq/issues/10281)
