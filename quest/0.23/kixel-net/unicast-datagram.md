# [S] Add Service::Datagram unicast forwarding to @kixel/net in JS

## Goal

`js/kixel-net` (`@kixel/net`) supports edge `Service::Datagram` (`0x11 DIAL_DATAGRAM`) 1:1 datagram tunneling over `kixel-00-wip` matching the `0.22.x` Rust implementation ([kixel-unicast-datagram.md](/quest/0.22.x/kixel-unicast-datagram.md)), with full Rust<->JS interop passing across `moq-relay`.

## Plan

Decided 2026-12-06 (maintainer, `/quest-plan` in [moq-dev/moq#10845](https://github.com/moq-dev/moq/pull/10845)):
- ✅ Ship native unicast `datagram` forwarding in `kixel-net`, `@kixel/net`, and `moq-relay` in `0.23`, keeping `datagram` as the wire and API primitive name (reserving `kixel-udp` for higher-level UDP proxy layers) so routed datagrams also carry raw IP VPN packets (rejected: naming the wire primitive `kixel-udp`; deferring datagrams past `0.23`).

Decided 2026-12-25 (maintainer):
- ✅ Split the additive Rust MVP (`rs/kixel-net`, `rs/moq-tokio`, opt-in `[kixel]` `rs/moq-relay`, and `drafts/draft-lcurley-kixel.md`) into [kixel-unicast-datagram.md](/quest/0.22.x/kixel-unicast-datagram.md), keeping `@kixel/net` JS edge datagram APIs and Rust<->JS interop here in `0.23`.

Steps:
- Implement edge `Service::Datagram` (`0x11 DIAL_DATAGRAM` flow-binding control stream, `ACCEPT`/`REFUSE(code)` verdicts, and `[context = 0x11, flow_id, payload]` datagram framing) dial and accept APIs in `js/kixel-net` (`@kixel/net`), gated by `dial`/`accept` grants and respecting transport datagram availability (`drafts/draft-lcurley-kixel.md` forbids listing `Service::Datagram` over a transport without datagrams).
- Add Rust<->JS interop tests exercising `Service::Datagram` dial/accept through `moq-relay`, negative auth tests proving `publish`/`subscribe`-only grants are refused, and live grant narrowing closure. Run `just check`, `just drafts check`, and `just test interop --all`.

Public API: `@kixel/net` `Service::Datagram` APIs. Wire: JS implementation of `Service::Datagram` framing on `kixel-00-wip`.

## Required

- [Add Service::Datagram unicast forwarding to kixel-net and opt-in moq-relay](/quest/0.22.x/kixel-unicast-datagram.md) - provides the `kixel-00-wip` wire spec, Rust `kixel-net` implementation, and `moq-relay` forwarding
- [Implement @kixel/net and @moq/net over kixel-00-wip in JS](/quest/0.23/kixel-net/js-kixel-net.md) - provides `@kixel/net` for JS `datagram` parity
