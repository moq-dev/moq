# [S] Default qmux require_protocol to true when app protocols are configured

## Goal

In both `rs/qmux` (`{tls,ws}::{Client,Server}`) and `js/qmux` (`SessionOptions`), configuring application protocols defaults `require_protocol` to `true` so endpoints stop offering or accepting bare `qmux-02`/`qmux-01`/`qmux-00` ALPNs unless the caller explicitly opts into bare-protocol fallback (or configures no application protocols).

Non-goals: removing bare `qmux-*` ALPNs when no application protocols are configured, or changing `qmux` publication ownership (tracked separately in `release/qmux-*-retire.md`).

## Plan

Decided 2026-12-15 (maintainer, `/quest-plan` opt-in behaviors audit):
- ✅ Default `require_protocol` to `true` whenever app protocols are configured across Rust and JS in `0.23` (rejected: keeping `false` by default).

Steps:
- `rs/qmux/src/tls.rs` & `rs/qmux/src/ws.rs`: invert or replace `require_protocol()` so configured app protocols suppress bare `qmux-*` ALPNs by default, keeping an explicit opt-out (`allow_bare_protocol()`) unless legacy relay bare-ALPN fallback is retired across both Rust paths and JS together.
- `rs/moq-tokio/src/websocket.rs`: update both WebSocket dial paths: normal dials (`rs/moq-tokio/src/websocket.rs:510-518`, which currently rely on `qmux::ws::Client`'s `require_protocol = false` default) must opt in via `allow_bare_protocol()`, and TLS-override dials (`supported_subprotocols` at `rs/moq-tokio/src/websocket.rs:956`, which append bare `qmux::Version::ALL` ALPNs) must stay consistent, unless legacy relay fallback is explicitly retired across Rust and JS together. Add a bare-ALPN fallback test covering normal dials (`rs/moq-tokio/src/websocket.rs` tests).
- `js/qmux/src/session.ts`: default `SessionOptions.requireProtocol` to `true` when `protocols` is non-empty, updating `js/net/src/connection/connect.ts` (which currently relies on `false` for legacy relays) and JS tests.
- Run `just test interop --all` (Rust + JS QMux/WebSocket interop) and verify against `just check`.
- Mark PR with `!` and list the change under `## Impact` for `MIGRATE.md`. Note `qmux` and `@moq/qmux` are off-minor `version.json` exemptions, so the breaking cut bumps their own minors per `RELEASE.md`.

Public API: breaking default/builder change in `qmux` and `@moq/qmux`. Wire: ALPN negotiation stops offering/accepting bare `qmux-*` when app protocols are configured.
