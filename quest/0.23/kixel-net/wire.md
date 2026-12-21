# [XL] Specify and implement the kixel-00-wip multiplexed link protocol

## Goal

`drafts/draft-lcurley-kixel.md`, `rs/kixel-net`, and `js/kixel-net` (`@kixel/net`, edge/claims-only mode in browsers with no browser route forwarding) specify and implement the `kixel-00-wip` link protocol: one QUIC ALPN (`kixel-00-wip`, plus matching WebTransport/WebSocket subprotocol) negotiating link identity, cost, priority, an opaque `SETUP` credential slot, prefix auth grants (including explicit `dial`/`accept` grants and verified caller identity on `moq_auth::Grant`), `GOAWAY` drain, probing, and supported services in a single unified `SETUP` with 0 extra round trips, running the Kixel Route Stream (`ROUTE`, `ROUTE_END`, `DEAD`, `DRAIN`, `CLAIM_START`/`UPDATE`/`END`, `CLAIM_FLOOR`, `CLAIM_REQUEST`, `SYNCED` with `(Path, Identity, Epoch, Service)`), and dispatching partitioned stream types and datagram flows to pluggable services.

## Plan

Decided 2026-12-06 (maintainer, `/quest-plan`):
- ✅ Single ALPN `kixel-00-wip` with 0 extra RTTs via one unified `SETUP` declaring service capabilities and partitioned stream-type namespaces (e.g., `0x00..0x0F` Kixel link control, `0x10..0x1F` Kixel unicast `stream`/`datagram`, `0x20..0x2F` MoQ data plane), allowing optimistic first-flight stream opens buffered until peer `SETUP` arrives (rejected: combined ALPNs like `kixel-00+moq-08`, which explode combinatorially across services; nested setups adding a round trip).
- ✅ Ship `@kixel/net` in `js/kixel-net` in `0.23` (edge/claims-only client, never forwarding routes) alongside Rust `rs/kixel-net` for Cross-Package Sync (rejected: Rust-only for `0.23`).
- ✅ Wire work targets `0.23` when `version.json` sets `phase = "breaking"`.

Decided 2026-12-20 (afk, `/quest-afk`, from [#12656](https://github.com/moq-dev/moq/issues/12656)):
- ✅ Carry signed credentials in an opaque `SETUP` credential slot on `kixel-00-wip` rather than `?auth=` URL query parameters, avoiding URL length and logging exposure on both native QUIC and browser WebTransport (rejected: keeping credentials in URL query parameters).
- ✅ Add an optional verified caller `identity` field to `moq_auth::Grant` (and `@moq/auth` `GrantSchema`) alongside `publish`/`subscribe`/`dial`/`accept` so relays authenticating via webhook can stamp verified caller provenance onto unicast `DIAL` streams, keeping it distinct from `Grant.publisher` in [stats-grant-publisher-id](/quest/0.23/stats-grant-publisher-id.md) (which attributes per-broadcast media stats) while coordinating rollout order for strict `deny_unknown_fields` / `z.strictObject` grant decoding (rejected: overloading `Grant.publisher` or `Grant.label` for caller identity).

Steps:
- Write `drafts/draft-lcurley-kixel.md` specifying `kixel-00-wip` framing, unified `SETUP` parameters (`Node ID`, `Cost`, `Priority`, opaque `Credential` slot, service capability negotiation), `AUTH` (with separate prefix grant scopes for multicast `publish`/`subscribe` vs. unicast `dial`/`accept` so media viewer tokens never implicitly authorize unicast traffic), `GOAWAY`, `PROBE`, Kixel Route Stream messages and strict `PROTOCOL_VIOLATION` bounds, and stream-type/datagram-context partitioning across services.
- Extend `moq_auth::Grant` (`rs/moq-auth`) and `@moq/auth` (`js/auth`) with independent `dial`/`accept` prefix grant scopes and optional bounded caller `identity` (omitted when absent; note rollout order alongside `Grant.publisher` in [stats-grant-publisher-id](/quest/0.23/stats-grant-publisher-id.md) because older relays reject unknown grant fields).
- Implement the `kixel-00-wip` link driver, codec, fuzzer targets, and pluggable service dispatch interface in `rs/kixel-net` (both routing-node mode and non-forwarding edge/claims-only mode).
- Implement `@kixel/net` in `js/kixel-net` supporting `kixel-00-wip` edge/claims-only sessions over WebTransport and `qmux` WebSockets (including the opaque `SETUP` credential slot), with service dispatch hooks for `@moq/net` and unicast streams/datagrams.
- Add Rust<->Rust and Rust<->JS interop and codec fuzz tests exercising 0-extra-RTT optimistic stream opening, opaque `SETUP` credentials, auth re-grants, `DEAD`/`DRAIN`, and malformed input bounds. Run `just check`, `just drafts check`, and `just test interop --all`.

Public API: `kixel-net` link client/server/service-registration APIs in Rust, `@kixel/net` in JS, and `moq_auth::Grant` / `@moq/auth` `dial`, `accept`, and caller `identity` fields. Wire: new unpublished `kixel-00-wip` ALPN and protocol draft (including opaque `SETUP` credential slot), plus strict-decoded `moq-auth` grant JSON fields.

## Related

- [Report opaque grant-supplied publisher IDs per live broadcast path](/quest/0.23/stats-grant-publisher-id.md) - also extends strict-decoded `moq_auth::Grant` (`Grant.publisher` for media stats, distinct from caller `Grant.identity`)
