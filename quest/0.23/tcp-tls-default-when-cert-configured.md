# [S] Default moq-tokio listen.tcp.tls on when a TLS identity is configured

## Goal

When `--listen-tcp-bind` is enabled and `listen.tcp.tls` is unset (`None`), `moq-tokio` serves TLS (`tls://`) automatically whenever a TLS identity is configured on the server, falling back to plaintext TCP only when no TLS identity exists or when the operator explicitly opts out with `listen.tcp.tls = false`.

Non-goals: requiring TLS certs on plaintext-only stream servers without a TLS identity, or changing Unix socket permissions/behavior.

## Plan

Decided 2026-12-15 (maintainer, `/quest-plan` opt-in behaviors audit):
- ✅ Default `listen.tcp.tls` to `true` whenever a TLS identity is configured, staying plaintext only when no TLS cert exists or `listen.tcp.tls = false` (rejected: always requiring TLS on `--listen-tcp-bind`; keeping plaintext default). Placed in `0.23` as a breaking config default change because existing deployments combining `[listen.tls]` with a plaintext `[listen.tcp]` listener (documented in `doc/bin/relay/config.md:35-43` and exercised in `rs/moq-relay/tests/integration/wire_stats.rs:42-45`) must add `listen.tcp.tls = false` to stay plaintext.

Steps:
- `rs/moq-tokio/src/server.rs` (`Server::new` around lines 339–405) and `rs/moq-tokio/src/tcp.rs`: resolve `config.tcp.tls` as `config.tcp.tls.unwrap_or(has_tls_identity)` where `has_tls_identity` is `tls.is_some() || config.tls.configured()`.
- Verify interaction with `validate_stream_only`, `Error::MtlsUnsupported`, and the non-loopback plaintext warning (warning still triggers when `listen.tcp.tls` resolves to `false` off loopback).
- Update CLI/TOML doc comments in `rs/moq-tokio/src/tcp.rs`, `doc/bin/relay/config.md` (explicitly setting `tls = false` in the plaintext local-worker example), and `rs/moq-relay/tests/integration/wire_stats.rs`.
- Add tests covering: `--listen-tcp-bind` with TLS cert (defaults to TLS), `--listen-tcp-bind` with TLS cert + `--listen-tcp-tls=false` (plaintext), and `--listen-tcp-bind` without TLS cert (plaintext).
- Mark PR with `!` and document `listen.tcp.tls = false` under `## Impact` for `MIGRATE.md`.

Public API: breaking config default change (`listen.tcp.tls` defaults to `true` when a TLS identity is configured; set `listen.tcp.tls = false` for plaintext TCP). Wire: none.
