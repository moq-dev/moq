# [L] Add native stream and datagram unicast forwarding to kixel-net and moq-relay

## Goal

`kixel-net`, `@kixel/net`, and `moq-relay` support native prefix-routed unicast `stream` (1-RTT hop-by-hop QUIC bidi stream splicing with native QUIC backpressure and clean half-close/reset, zero MoQ framing or media caching) and unreliable `datagram` forwarding (hop-by-hop QUIC datagrams for UDP tunnels and VPN IP packets), authorized by explicit unicast `dial`/`accept` prefix grants (distinct from broadcast `publish`/`subscribe` grants) and routed through `kixel_net::route::Node`.

## Plan

Decided 2026-12-06 (maintainer, `/quest-plan` in [moq-dev/moq#10845](https://github.com/moq-dev/moq/pull/10845)):
- ✅ Ship native unicast forwarding in `kixel-net`, `@kixel/net`, and `moq-relay` in `0.23` so downstream consumers (`kixel.ai` tunnels, command streams, and future VPNs) stop tunneling TCP/UDP over MoQ tracks and avoid MoQ's live-media paused-credit evictions (rejected: deferring unicast forwarding to `m4`). This decision supersedes both `quest/m3/README.md`'s 2026-11-14 placement of mesh libraries downstream and the `draft-lcurley-moq-socket` rationale in [proxy](/quest/m3/proxy/README.md): unicast lives in `rs/kixel-net` (outside MoQ) and starts in this workspace until `kixel-net` is extracted to its own repository.
- ✅ Keep `stream` and `datagram` as the `kixel-net` wire and API primitive names, reserving `kixel-tcp` and `kixel-udp` for higher-level TCP/UDP proxy layers, because routed streams also carry command stdin/stdout and RPCs and routed datagrams also carry raw IP VPN packets (rejected: naming the wire primitives `kixel-tcp` and `kixel-udp`).
- ✅ Wire work targets `0.23` in `m3` (gated on `version.json` `phase = "wire"` after the `0.22.0` post-cut re-split).

Steps:
- Specify the `stream` (`DIAL(path, node?, identity?, protocol)` bidi stream + splice/reset semantics) and `datagram` (flow/prefix-addressed unreliable datagram forwarding) service extensions in `drafts/draft-lcurley-kixel.md`, gated by explicit unicast `dial` and `accept` prefix grants in `kixel_net::auth::Grant` (never reusing MoQ `publish` or `subscribe` grants, so read-only media viewer tokens cannot dial or accept unicast streams or datagrams).
- Implement `stream` dial/accept/hop-by-hop splice and `datagram` send/recv/forward in `rs/kixel-net`, bounded per session/peer so a slow unicast stream exerts QUIC stream backpressure without stalling unrelated streams or shedding bytes through a media cache.
- Implement edge `stream` and `datagram` APIs in `js/kixel-net` (`@kixel/net`).
- Wire `stream` and `datagram` forwarding into `rs/moq-relay` under the explicit `dial`/`accept` grants (no bypass of grant boundaries; configurable/opt-in limits for concurrent streams and datagram flows).
- Add multi-hop integration tests (including negative auth tests proving a `subscribe`-only or `publish`-only media token is refused for `stream` and `datagram`) and benchmarks comparing 2-hop `kixel-net` `stream` setup latency (1 RTT), throughput, and concurrent slow bulk streams (verifying zero eviction across N concurrent streams under bufferbloat) plus unreliable `datagram` forwarding and Rust<->JS interop. Run `just check`, `just drafts check`, and `just test interop --all`.

Public API: `kixel-net` and `@kixel/net` `stream`/`datagram` dial and accept APIs, explicit `dial`/`accept` grant fields in `kixel_net::auth::Grant`, and `moq-relay` forwarding limits/config. Wire: `stream` and `datagram` service framing on `kixel-01-wip` (wire phase).

## Required

- [kixel-01-wip link protocol](/quest/m3/kixel-net/wire.md) - provides the `kixel-01-wip` link, unified auth grants, and service dispatch

## Related

- [Delete the proxied streams epic](/quest/m3/proxy/README.md) - earlier MoQ-layer `PROXY` design whose `moq-socket` rationale this supersedes in `kixel-net`
