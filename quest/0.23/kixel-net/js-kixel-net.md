# [L] Implement @kixel/net and @moq/net over kixel-00-wip in JS

## Goal

`js/kixel-net` (`@kixel/net`, edge/claims-only mode in browsers with no browser route forwarding) implements the `kixel-00-wip` link client over WebTransport and `qmux-01.kixel-00-wip` WebSockets (unified `SETUP` with the opaque credential slot, `AUTH`, `GOAWAY`, `PROBE`, Kixel Route Stream claims, and unicast `Service::Stream` with optimistic first flight, pre-bytes `ACCEPT`/`REFUSE(code)`, and acceptor metadata), `@moq/net` (`js/net`) runs hop-by-hop MoQ (`0x20..0x2F`) over `@kixel/net`, and Rust<->JS interop passes cleanly before `0.23` cuts.

## Plan

Decided 2026-12-06 (maintainer, `/quest-plan` in [moq-dev/moq#10845](https://github.com/moq-dev/moq/pull/10845)):
- ✅ Ship `@kixel/net` in `js/kixel-net` in `0.23` (edge/claims-only client, never forwarding routes) alongside Rust `rs/kixel-net` for Cross-Package Sync (rejected: Rust-only for `0.23`).

Decided 2026-12-21 (maintainer, `/quest-plan` for [#12656](https://github.com/moq-dev/moq/issues/12656)):
- ✅ Keep `@kixel/net` JS and `@moq/net`-over-`@kixel/net` in `0.23` so the additive Rust MVP lands in `0.22.x` while Cross-Package Sync completes before `0.23` cuts (rejected: blocking `0.22.x` Rust MVP on browser `@kixel/net`).

Steps:
- Create `js/kixel-net` (`@kixel/net`) implementing `kixel-00-wip` edge/claims-only sessions over WebTransport and `qmux-01.kixel-00-wip` WebSockets: unified `SETUP` (including the opaque `Credential` slot so browsers avoid `?auth=` URL query parameters), `AUTH` (independent `publish`/`subscribe` and `dial`/`accept` prefix grants), `GOAWAY`, `PROBE`, Kixel Route Stream claims, optimistic 0-extra-RTT stream opens, and pluggable service dispatch.
- Implement edge `Service::Stream` (`0x10..0x1F`) dial and accept APIs in `@kixel/net` (including optimistic first-flight bytes, pre-bytes `ACCEPT` / `REFUSE(code)` verdicts, matched claim prefix, `DIAL.protocol`, and the dialer's metadata).
- Wire `@moq/net` (`js/net`) to register MoQ data-plane streams (`0x20..0x2F`) as a service on `@kixel/net` links (mirroring `rs/moq-net`'s `kixel-net` < `moq-net` layering).
- Add Rust<->JS interop tests exercising `kixel-00-wip` link setup, opaque `SETUP` credentials, `AUTH` re-grants, `GOAWAY`, simultaneous MoQ multicast + unicast `Service::Stream`, and negative auth refusals. Run `just check`, `just drafts check`, and `just test interop --all`.

Public API: new `@kixel/net` package in `js/kixel-net` and `@moq/net` Kixel service registration APIs in `js/net`. Wire: JS implementation of `kixel-00-wip` matching `drafts/draft-lcurley-kixel.md`.

## Required

- [Run hop-by-hop MoQ as a kixel-00-wip service on opt-in 0.22.x relays](/quest/0.22.x/kixel-net/moq-service.md) - provides the Rust `kixel-00-wip` link, unicast `Service::Stream`, and MoQ service to interop against

## Related

- [`kixel_net::link`](/rs/kixel-net/src/link/mod.rs) and [draft-lcurley-kixel](/drafts/draft-lcurley-kixel.md) - Rust link driver and wire specification
- [Add moq-lite-08-wip and enable kixel-00-wip by default](/quest/0.23/kixel-net/lite-08-and-defaults.md) - promotes `kixel-00-wip` to default once Rust and JS interop
- [Ship shared-.wasm crate family and retire the JS protocol port](/quest/0.23/rust2-wasm/retire-js-protocol-port.md) - if `rust2-wasm` retires hand-written `js/net` before this quest runs in `0.23`, target whichever JS implementation (hand-written or `rust2-wasm` shared-`.wasm` compiling `rs/kixel-net`) is active when `0.23` opens
