# [L] Add native stream and datagram unicast forwarding to kixel-wire, @kixel/net, and moq-relay embedders

## Goal

`rs/kixel-wire` and `js/kixel-net` (`@kixel/net`) support native prefix-routed unicast `stream` (1-RTT hop-by-hop QUIC bidi stream splicing with native QUIC backpressure and clean half-close/reset, zero MoQ framing or media caching) and unreliable `datagram` forwarding (hop-by-hop QUIC datagrams bound via a flow-setup control stream for UDP tunnels and VPN IP packets), authorized by explicit unicast `dial`/`accept` prefix grants carried across `kixel_net::auth`, `rs/moq-auth`, and `js/auth` (distinct from broadcast `publish`/`subscribe` grants) and routed through service-scoped `kixel_net::route::Node`. Unicast forwarding is exposed in `rs/moq-relay` only as an opt-in/embedder-only seam (disabled by default in standalone `moq-relay`, keeping default live-media relays free of tunneling).

## Plan

Decided 2026-12-06 (maintainer, `/quest-plan` in [moq-dev/moq#10845](https://github.com/moq-dev/moq/pull/10845)):
- ✅ Ship native unicast forwarding in `kixel-net`/`kixel-wire` and `@kixel/net` in `0.23` so downstream consumers (`kixel.ai` tunnels, command streams, and future VPNs) stop tunneling TCP/UDP over MoQ tracks and avoid MoQ's live-media paused-credit evictions (rejected: deferring unicast forwarding to `m4`).
- ✅ Keep `stream` and `datagram` as the wire and API primitive names, reserving `kixel-tcp` and `kixel-udp` for higher-level TCP/UDP proxy layers (rejected: naming wire primitives `kixel-tcp`/`kixel-udp`).
- ✅ Wire work targets `0.23` in `m3` (gated on `version.json` `phase = "wire"`).

Decided 2026-12-07 (maintainer, `/quest-plan`):
- ✅ Keep unicast forwarding opt-in/embedder-only outside default `moq-relay`, implement it in sibling crate `rs/kixel-wire` (not inside sans-IO `rs/kixel-net`), explicitly require synchronized `rs/moq-auth` + `js/auth` (`dial`/`accept` grants) and a unicast datagram flow-setup control stream (`Flow ID` <-> `(path, node?, identity?)`, since 4 KB paths cannot fit in 1,200-byte QUIC datagrams), and add a `phase = "wire"` gate.

Steps:
- Specify the `stream` (`DIAL(path, node?, identity?, protocol)` bidi stream + splice/reset semantics, defining what `identity` names for unicast) and `datagram` (flow-registration bidi control stream binding a short `Flow ID` to `(path, node?, identity?)` with teardown/GC on stream close, plus unreliable datagram packets tagged by `Flow ID`) service extensions in `drafts/draft-lcurley-kixel.md`.
- Enforce explicit unicast `dial` and `accept` prefix grants in `kixel_net::auth`, `rs/moq-auth`, and `js/auth` (never reusing MoQ `publish` or `subscribe` grants, so read-only media viewer tokens cannot dial or accept unicast streams or datagrams).
- Implement `stream` dial/accept/hop-by-hop splice and `datagram` flow-setup/send/recv/forward in `rs/kixel-wire`, bounded per session/peer so a slow unicast stream exerts QUIC stream backpressure without stalling unrelated streams or shedding bytes through a media cache.
- Implement edge `stream` and `datagram` APIs in `js/kixel-net` (`@kixel/net`).
- Expose an opt-in/embedder-only hook in `rs/moq-relay` to register `kixel-wire`'s unicast `stream`/`datagram` service on `kixel-00-wip` links under explicit `dial`/`accept` grants and per-peer stream/flow limits (off by default in standalone `moq-relay`).
- Add multi-hop integration tests (including negative auth tests proving a `subscribe`-only or `publish`-only media token is refused for `stream` and `datagram`) and benchmarks comparing 2-hop `stream` setup latency (1 RTT), throughput, and concurrent slow bulk streams (verifying zero eviction across N concurrent streams under bufferbloat) plus unreliable `datagram` forwarding and Rust<->JS interop. Run `just check`, `just drafts check`, and `just test interop --all`.

Public API: `kixel-wire` and `@kixel/net` `stream`/`datagram` dial and accept APIs, explicit `dial`/`accept` grant fields across `kixel_net::auth`, `moq-auth`, and `@moq/auth`, and an opt-in embedder service hook in `moq-relay`. Wire: `stream` and `datagram` (flow-setup + packet) service framing on `kixel-00-wip` (wire phase).

## Waiting

- Maintainer: open `version.json` `phase = "wire"` (verify `version.json` reports `"phase": "wire"`).

## Required

- [kixel-00-wip link protocol](/quest/m3/kixel-net/wire.md) - provides the `rs/kixel-wire` link, service-scoped routing, unified auth grants, and service dispatch

## Related

- [Delete the proxied streams epic](/quest/m3/proxy/README.md) - earlier MoQ-layer `PROXY` design whose `moq-socket` rationale this supersedes in `kixel-wire`
