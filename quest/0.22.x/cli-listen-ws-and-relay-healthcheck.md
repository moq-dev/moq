# [M] Add WebSocket/TLS support to moq --listen and a built-in moq-relay healthcheck

## Goal

`moq --listen` terminates TLS on its TCP web listener when real `--listen-tls-cert`/`--listen-tls-key` files are configured and upgrades WebSocket (`qmux`) connections so Safari/iOS and Firefox `< 153` clients can connect directly without hitting `404 Not found`, and `moq-relay` provides a built-in healthcheck probe so `FROM scratch` Docker images support `HEALTHCHECK` without grafting BusyBox.

Non-goals: changing `moq-relay` first-run auth/TLS validation (tracked in [relay-first-run-auth-and-tls](/quest/0.22.0/relay-first-run-auth-and-tls.md)), adding built-in ACME (tracked in [relay-standalone-acme](/quest/0.22.x/relay-standalone-acme.md)), or changing any library public API or wire format.

## Plan

Decided 2026-12-25 (maintainer, self-hosting audit): ✅ add WebSocket + TLS support to `moq --listen` and a built-in `moq-relay` healthcheck probe in `0.22.x` as additive binary features.

Steps:

1. **Add TLS and WebSocket (`qmux`) support to `moq --listen` (`rs/moq-cli/src/main.rs`, `rs/moq-cli/src/web.rs`)**:
   - Update `rs/moq-cli/src/web.rs:94-127` and its caller in `rs/moq-cli/src/main.rs:171-176` so when `--listen-tls-cert`/`--listen-tls-key` (real certs) are provided, the TCP listener terminates TLS instead of serving plaintext HTTP on port 443, and upgrade incoming WebSocket requests into MoQ sessions via `qmux` (matching `moq-relay`'s WebSocket listener) so Safari/iOS and Firefox `< 153` clients work against `moq --listen` rather than hitting `404 Not found`.
   - Preserve plain-HTTP `/certificate.sha256` + `ws://` when using `--listen-tls-generate` so `http://` dev pinning continues working seamlessly.
   - Add an integration test connecting a WebSocket client to `moq --listen` under both `--listen-tls-generate` and file-backed TLS certs.
2. **Built-in `moq-relay` healthcheck probe (`rs/moq-relay/src/main.rs`, `Dockerfile`, `test/smoke/runner.Dockerfile`)**:
   - Add a lightweight probe CLI flag/subcommand (e.g. `moq-relay --healthcheck <url>` probing `http://127.0.0.1:<port>/health` or `/certificate.sha256` with a short timeout and exiting 0/1) so `FROM scratch` containers (`Dockerfile`) work with standard Docker `HEALTHCHECK` without installing BusyBox or `curl`.
   - Document the `HEALTHCHECK` snippet in `doc/setup/hosting.md` and remove the `busybox:stable-musl` graft from `test/smoke/runner.Dockerfile:4-5` if no other shell command needs it.
3. **Verification**:
   - Run `just rs test`, `just test interop`, and `just ci`.

Public API: none (binary CLI behavior only). Wire: none.

## Related

- [Fail fast on missing moq-relay auth and let web.https share generated TLS certs](/quest/0.22.0/relay-first-run-auth-and-tls.md) - sibling `0.22.0` relay bug fixes
- [Fix Linux systemd packaging, Let's Encrypt cert access, and non-Nix installer drift](/quest/0.22.0/self-hosting-linux-packaging.md) - sibling self-hosting packaging fixes
- [Add built-in TLS-ALPN-01 ACME certificate provisioning to standalone moq-relay](/quest/0.22.x/relay-standalone-acme.md) - automated TLS provisioning on UDP/TCP 443
