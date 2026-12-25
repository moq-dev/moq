# [XS] Bump web-transport-proto for HTTP/3 CONNECT authority/path validation

## Goal

Adopt the upstream `web-transport-proto` release fixing [moq-dev/web-transport#732](https://github.com/moq-dev/web-transport/issues/732) so HTTP/3 WebTransport `CONNECT` rejects `:authority` `?`-smuggling (such as `:authority = host/other?jwt=T&x=` paired with `:path = /allowed`) and non-slash `:path` values before URL parsing.

Non-goals: changing public `moq-tokio` APIs.

## Plan

`rs/moq-tokio/src/quic/web/connect.rs:33` relies on `web_transport_proto::ConnectRequest::read` (`web-transport-proto` `0.7.1`), which formats `"{scheme}://{authority}{path_and_query}"` before `Url::parse` and drops the raw pseudo-headers. Local post-parse guards in `moq-tokio` catch `@` and `#` smuggling but cannot detect `?`-smuggling after concatenation.

Steps once [moq-dev/web-transport#732](https://github.com/moq-dev/web-transport/issues/732) ships a patched `web-transport-proto` release:
- Bump `web-transport-proto` in `Cargo.toml` / `Cargo.lock` (and regenerate `rs/Cargo.nix` via `just rs cargo-nix` if needed).
- Add regression tests in `rs/moq-tokio/src/quic/web/` encoding raw HTTP/3 `CONNECT` headers with `:authority = relay.example.com/other-tenant?jwt=T&x=` + `:path = /allowed`, userinfo in `:authority`, `#` in `:authority`/`:path`, and non-slash `:path`, confirming `Connecting::accept` rejects every form.
- Run `quest gate cargo test -p moq-tokio` and `quest gate just check`.

Public API: none. Wire: none (rejects malformed HTTP/3 `CONNECT` pseudo-headers).

## Waiting

- moq-dev/web-transport: fix and publish `web-transport-proto` for https://github.com/moq-dev/web-transport/issues/732 (check issue status and crates.io for the patched release)

## Related

- [Reject URL authority/path/query smuggling in WebSocket Host and guard WebTransport CONNECT userinfo/fragments](/quest/0.22.0/security-hardening/url-authority-smuggling-guard.md) - immediate WebSocket `Host` fix and local `@`/`#` defense-in-depth
