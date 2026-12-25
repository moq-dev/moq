# [S] Fail fast on missing moq-relay auth and let web.https share generated TLS certs

## Goal

Standalone `moq-relay` fails before binding sockets or logging `listening` when no auth source is configured (with a CLI-appropriate error instead of leaking `Relay::admissions`), and `[web.https]` can reuse the in-memory certificate created by `--listen-tls-generate` so local Safari/iOS/Firefox `< 153` HTTPS/WSS development works without writing self-signed PEM files to disk.

Non-goals: changing `Relay::load` for Rust embedders who take `Relay::admissions`, adding WebSocket/TLS to `moq --listen` or a Docker healthcheck flag (tracked in [cli-listen-ws-and-relay-healthcheck](/quest/0.22.x/cli-listen-ws-and-relay-healthcheck.md)), or adding built-in ACME (tracked in [relay-standalone-acme](/quest/0.22.x/relay-standalone-acme.md)).

## Plan

Decided 2026-12-25 (maintainer, self-hosting audit): ✅ fix standalone `moq-relay` early auth validation and `[web.https]` sharing of `--listen-tls-generate` certificates in `0.22.0` without changing embedder library signatures.

Steps:

1. **Fail fast on missing `[auth]` in standalone `moq-relay` (`rs/moq-relay/src/main.rs`)**:
   - Check `config.auth.is_empty()` in `rs/moq-relay/src/main.rs` before calling `Relay::load(config)` (leaving `Relay::load` untouched for embedders that consume `Relay::admissions`), failing before binding sockets or logging `listening` with a concise CLI-facing message pointing to `--auth-public` and `--auth-url` (without leaking `Relay::admissions`).
   - Add an integration test spawning the `moq-relay` binary with `--listen 127.0.0.1:0 --listen-tls-generate localhost` and no auth flags, asserting it exits non-zero without logging `listening` or mentioning `Relay::admissions`.
2. **Allow `[web.https]` to share `--listen-tls-generate` certificates (`rs/moq-relay/src/config.rs`, `rs/moq-relay/src/web.rs`)**:
   - Remove the restriction in `rs/moq-relay/src/config.rs:636-646` that refuses `[web.https]` when `listen.tls` uses `generate` instead of disk PEM pairs: pass the loaded/generated `moq_tokio::tls::Serve` (or shared cert identity) from `listen.tls` into `web::Web` when `web.https.cert`/`key` are unset so local Safari/Firefox `< 153` HTTPS/WSS testing works with `--listen-tls-generate localhost`.
   - Add an integration test verifying `moq-relay` with `--listen-tls-generate localhost` and `--web-https-listen 127.0.0.1:0` serves both QUIC WebTransport and WSS using the same generated certificate.
3. **Verification**:
   - Run `just rs test`, `just test interop`, and `just ci`.

Public API: none (binary CLI/config behavior only; `moq_relay::Relay::load` embedder API stays unchanged). Wire: none.

## Related

- [Fix Linux systemd packaging, Let's Encrypt cert access, and non-Nix installer drift](/quest/0.22.0/self-hosting-linux-packaging.md) - sibling `0.22.0` self-hosting fixes
- [Add WebSocket/TLS support to moq --listen and a built-in moq-relay healthcheck](/quest/0.22.x/cli-listen-ws-and-relay-healthcheck.md) - additive `moq --listen` and Docker healthcheck features
- [Expose structured connection state and bounded fault ring-buffer handle on js/net Connection](/quest/0.22.x/js-net-connection-diagnostics.md) - surfaces browser transport/fallback failure details
