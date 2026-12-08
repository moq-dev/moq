# [XL] Specify and implement the kixel-00-wip multiplexed link protocol in kixel-wire and @kixel/net

## Goal

`drafts/draft-lcurley-kixel.md`, a new sibling wire crate `rs/kixel-wire` (sitting beside `rs/moq-wire`, keeping `rs/kixel-net` strictly sans-IO below `moq-net` so wire edits never trigger a 41-crate rebuild cascade), and `js/kixel-net` (`@kixel/net`, edge/claims-only mode in browsers with no browser route forwarding) specify and implement the `kixel-00-wip` link protocol: one QUIC ALPN (`kixel-00-wip`, plus matching WebTransport/WebSocket subprotocol) negotiating link identity, cost, priority, per-service prefix auth grants, `GOAWAY` drain, probing, and supported services in a single unified `SETUP` with 0 extra round trips, running the service-scoped Kixel Route Stream (`ROUTE`, `ROUTE_END`, `DEAD`, `DRAIN`, `CLAIM_START`/`UPDATE`/`END`, `CLAIM_FLOOR`, `CLAIM_REQUEST`, `SYNCED` with `(Path, Identity, Epoch, Service)`), and dispatching partitioned stream types and datagram contexts to pluggable services.

## Plan

Decided 2026-12-06 (maintainer, `/quest-plan`):
- ✅ Single ALPN `kixel-00-wip` with 0 extra RTTs via one unified `SETUP` declaring service capabilities and partitioned stream-type namespaces, allowing optimistic first-flight stream opens buffered until peer `SETUP` arrives (rejected: combined ALPNs like `kixel-00+moq-08`; nested setups adding an RTT).
- ✅ Ship `@kixel/net` in `js/kixel-net` in `0.23` (edge/claims-only client, never forwarding routes) alongside Rust for Cross-Package Sync (rejected: Rust-only for `0.23`).
- ✅ Wire work targets `0.23` in `m3` (gated on `version.json` `phase = "wire"`).

Decided 2026-12-07 (maintainer, `/quest-plan`):
- ✅ Keep `rs/kixel-net` strictly sans-IO core primitives and `route/` below `moq-net` (matching [moq-dev/moq#11083](https://github.com/moq-dev/moq/pull/11083)), and place the async `kixel-00-wip` wire codec and link driver in a sibling crate `rs/kixel-wire` beside `rs/moq-wire` to preserve `moq-wire-crate.md`'s build isolation (rejected: placing `kixel-00-wip` wire inside `rs/kixel-net` below `moq-net`).
- ✅ Explicitly require service-scoped `route::Router` resolution, exact stream-type and datagram-context ID tables, and synchronized `rs/moq-auth`/`js/auth` capability grant updates, gated on `phase = "wire"` and a wire-spec `/quest-plan`.

Before implementation starts, settle in `/quest-plan`:
- **Service-scoped routing in `kixel_net::route::Router`:** Define how `(Path, Identity, Epoch, Service)` keys route resolution and `CLAIM_REQUEST` filtering so a unicast claim at `a/b` never shadows a MoQ claim at `a`.
- **Exact stream-type and datagram-context ID tables:** Fix concrete non-overlapping ranges for link control, unicast `stream`/`datagram`, and MoQ data-plane streams, plus leading datagram type/context IDs compatible with 1,200-byte MTUs.
- **Per-service capability grants & auth sync:** Define extensible per-service grants in `kixel_net::auth::Grant` / `AUTH_OK` (rather than hardcoding MoQ-specific fields inside media-agnostic `kixel-net`), and align `rs/moq-auth` + `js/auth` (`Claims`, `Scope`, `Permissions`, HTTP lease contract) to carry service-scoped grants.

Steps:
- Write `drafts/draft-lcurley-kixel.md` specifying `kixel-00-wip` framing, unified `SETUP`, `AUTH`, `GOAWAY`, `PROBE`, service-scoped Kixel Route Stream messages with strict `PROTOCOL_VIOLATION` bounds, and exact stream-type and datagram-context tables.
- Update `rs/kixel-net`'s `route::Router` for service-scoped claims/resolution and implement the `kixel-00-wip` link driver, codec, fuzzer targets, and pluggable service dispatch interface in `rs/kixel-wire` (routing-node mode and non-forwarding edge/claims-only mode).
- Update `rs/moq-auth` and `js/auth` in sync for service-scoped grants.
- Implement `@kixel/net` in `js/kixel-net` supporting `kixel-00-wip` edge/claims-only sessions over WebTransport and `qmux` WebSockets, with service dispatch hooks for unicast streams and datagrams.
- Add Rust<->Rust and Rust<->JS interop and codec fuzz tests exercising 0-extra-RTT optimistic stream opening, auth re-grants, `DEAD`/`DRAIN`, service isolation, and malformed input bounds. Run `just check`, `just drafts check`, and `just test interop --all`.

Public API: `kixel-wire` link client/server/service-registration APIs in Rust, service-scoped `kixel_net::route`/`auth` updates, `moq-auth`/`js/auth` grant extensions, and `@kixel/net` in JS. Wire: new unpublished `kixel-00-wip` ALPN and protocol draft (wire phase).

## Waiting

- Maintainer (action): run a wire-spec `/quest-plan` to settle service-scoped `route::Router` semantics, exact stream/datagram ID tables, and per-service `AUTH` / `moq-auth` grant encoding before implementation starts (verify: Plan records settled wire tables and this wait is deleted).
- Maintainer: open `version.json` `phase = "wire"` (verify `version.json` reports `"phase": "wire"`).

## Required

- [Extract kixel-net foundation](/quest/m3/kixel-net/extract.md) - provides the sans-IO `route::Router`, `route::Node`, `Path`, `Identity`, `auth`, and `transport` primitives
