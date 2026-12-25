# [S] Reject URL authority/path/query smuggling in WebSocket Host and guard WebTransport CONNECT userinfo/fragments

## Goal

Completely close HTTP/1.1 WebSocket `Host` header smuggling into `url::Url` in `moq-relay` and `moq-tokio`, and add local defense-in-depth rejecting userinfo (`@`) and fragment (`#`) smuggling on HTTP/3 WebTransport `CONNECT` URLs in `moq-tokio` (while tracking full HTTP/3 `:authority` `?`-smuggling closure via upstream [moq-dev/web-transport#732](https://github.com/moq-dev/web-transport/issues/732)).

Non-goals: modifying `web-transport-proto` inside this repo or claiming local post-parse checks can detect HTTP/3 `:authority` `?`-smuggling after `web-transport-proto` joins `:authority` and `:path` (that requires bumping `web-transport-proto` in [Bump web-transport-proto for HTTP/3 CONNECT authority/path validation](/quest/0.22.0/security-hardening/web-transport-proto-authority-bump.md)).

## Plan

Verified state on `main` (`ca356acb19`):
- `rs/moq-relay/src/websocket.rs:48-57` interpolates the raw `Host` header into `url::Url::parse(&format!("ws://{host}{}", uri.path_and_query().map_or("/", |v| v.as_str())))` without validating `host` as an `http::uri::Authority` (unlike `dialed_host` in `rs/moq-relay/src/web.rs:1114-1126`). Hyper accepts `/`, `?`, `#`, and `@` in `Host`, so `Host: relay.example.com/other-tenant?jwt=override#` replaces `url.path()` and `url.query()` and buries the real request-target in `url.fragment()`.
- `rs/moq-tokio/src/websocket.rs:983-990` (`websocket_request_url`) has the identical `Url::parse(&format!("ws://{host}{uri}"))` vulnerability.
- `rs/moq-tokio/src/quic/web/connect.rs:33-36` calls `web_transport_proto::ConnectRequest::read(&mut recv)` (`web-transport-proto` `0.7.1`), which performs `Url::parse(&format!("{scheme}://{authority}{path_and_query}"))` and discards the raw pseudo-headers. Post-parse checks in `moq-tokio` can catch `#` (fragment) and `@` (userinfo) smuggling immediately, whereas `:authority = host/other?jwt=T&x=` + `:path = /allowed` produces a fragment-free, userinfo-free URL and can only be caught upstream in `web-transport-proto` ([moq-dev/web-transport#732](https://github.com/moq-dev/web-transport/issues/732)).

Implementation:
- **Strict WebSocket URL reconstruction (`rs/moq-relay/src/websocket.rs`, `rs/moq-tokio/src/websocket.rs`)**:
  - Parse `Host` (and any `uri.authority()`) via `http::uri::Authority`, rejecting any value that fails to parse or contains userinfo (`@`), `/`, `?`, `#`, or whitespace.
  - Require `path_and_query` to start with `/` and contain no `#` fragment.
  - Validate the resulting `Url` has `username().is_empty()`, `password().is_none()`, `fragment().is_none()`, and `host_str().is_some()`, returning `400 Bad Request` / rejecting the upgrade on any violation.
  - Reuse one small helper or matching validation across both `rs/moq-relay/src/websocket.rs` and `rs/moq-tokio/src/websocket.rs`.
- **Local `@`/`#` defense-in-depth on WebTransport `CONNECT` (`rs/moq-tokio/src/quic/web/connect.rs`)**:
  - Immediately after `web_transport_proto::ConnectRequest::read(&mut recv)` returns `request`, reject any `request.url` carrying non-empty `username()`, `password().is_some()`, or `fragment().is_some()` (blocking `@` and `#` forms now while `web-transport-proto-authority-bump.md` delivers full `:authority`/`:path` validation including `?`-smuggling once upstream ships).

Verification:
- Unit tests in `rs/moq-relay/src/websocket.rs` and `rs/moq-tokio/src/websocket.rs`:
  - Reject WebSocket upgrade requests with `Host: relay.example.com/other?jwt=x#`, `Host: relay.example.com/other?jwt=T&x=`, `Host: user@relay.example.com`, `Host: relay.example.com?q=1`, and non-slash or `#`-bearing URIs with `400 Bad Request` / `None`.
  - Accept valid `Host` values (`example.com`, `example.com:4443`, `127.0.0.1:4443`, `[::1]:4443`) with paths and queries intact.
- Unit test in `rs/moq-tokio/src/quic/web/` confirming `Connecting::accept` rejects `ConnectRequest` URLs containing a fragment or userinfo.
- Run `quest gate cargo test -p moq-tokio -p moq-relay`.

Public API: none. Wire: none (rejects malformed HTTP `Host` / `CONNECT` inputs).

## Related

- [Bump web-transport-proto for HTTP/3 CONNECT authority/path validation](/quest/0.22.0/security-hardening/web-transport-proto-authority-bump.md) - closes HTTP/3 `:authority` `?`-smuggling once upstream releases
