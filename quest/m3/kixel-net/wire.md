# [XL] Specify and implement the kixel-01-wip multiplexed link protocol

## Goal

`drafts/draft-lcurley-kixel.md`, `rs/kixel-net`, and `js/kixel-net` (`@kixel/net`, edge/claims-only mode in browsers with no browser route forwarding) specify and implement the `kixel-01-wip` link protocol: one QUIC ALPN (`kixel-01-wip`, plus matching WebTransport/WebSocket subprotocol) negotiating link identity, cost, priority, prefix auth grants, `GOAWAY` drain, probing, and supported services in a single unified `SETUP` with 0 extra round trips, running the Kixel Route Stream (`ROUTE`, `ROUTE_END`, `DEAD`, `DRAIN`, `CLAIM_START`/`UPDATE`/`END`, `CLAIM_FLOOR`, `CLAIM_REQUEST`, `SYNCED` with `(Path, Identity, Epoch, Service)`), and dispatching partitioned stream types and datagram flows to pluggable services.

## Plan

Decided 2026-12-06 (maintainer, `/quest-plan`):
- ✅ Single ALPN `kixel-01-wip` with 0 extra RTTs via one unified `SETUP` declaring service capabilities and partitioned stream-type namespaces (e.g., `0x00..0x0F` Kixel link control, `0x10..0x1F` Kixel unicast `stream`/`datagram`, `0x20..0x2F` MoQ data plane), allowing optimistic first-flight stream opens buffered until peer `SETUP` arrives (rejected: combined ALPNs like `kixel-01+moq-08`, which explode combinatorially across services; nested setups adding a round trip).
- ✅ Ship `@kixel/net` in `js/kixel-net` in `0.23` (edge/claims-only client, never forwarding routes) alongside Rust `rs/kixel-net` for Cross-Package Sync (rejected: Rust-only for `0.23`).
- ✅ Wire work targets `0.23` in `m3` (gated on `version.json` `phase = "wire"` after the `0.22.0` post-cut re-split).

Steps:
- Write `drafts/draft-lcurley-kixel.md` specifying `kixel-01-wip` framing, unified `SETUP` parameters (`Node ID`, `Cost`, `Priority`, `Token`, service capability negotiation), `AUTH` (with separate prefix grant scopes for multicast `publish`/`subscribe` vs. unicast `dial`/`accept` so media viewer tokens never implicitly authorize unicast traffic), `GOAWAY`, `PROBE`, Kixel Route Stream messages and strict `PROTOCOL_VIOLATION` bounds, and stream-type/datagram-context partitioning across services.
- Implement the `kixel-01-wip` link driver, codec, fuzzer targets, and pluggable service dispatch interface in `rs/kixel-net` (both routing-node mode and non-forwarding edge/claims-only mode).
- Implement `@kixel/net` in `js/kixel-net` supporting `kixel-01-wip` edge/claims-only sessions over WebTransport and `qmux` WebSockets, with service dispatch hooks for `@moq/net` and unicast streams/datagrams.
- Add Rust<->Rust and Rust<->JS interop and codec fuzz tests exercising 0-extra-RTT optimistic stream opening, auth re-grants, `DEAD`/`DRAIN`, and malformed input bounds. Run `just check`, `just drafts check`, and `just test interop --all`.

Public API: `kixel-net` link client/server/service-registration APIs in Rust and `@kixel/net` in JS. Wire: new unpublished `kixel-01-wip` ALPN and protocol draft (wire phase).

## Required

- [Extract kixel-net foundation](/quest/m3/kixel-net/extract.md) - provides the sans-IO `route::Router`, `route::Node`, `Path`, `Identity`, `auth`, and `transport` primitives
