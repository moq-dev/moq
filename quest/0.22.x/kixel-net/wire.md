# [L] Specify and implement the Rust kixel-00-wip link protocol

## Goal

`drafts/draft-lcurley-kixel.md` and `rs/kixel-net` specify and implement the `kixel-00-wip` multiplexed link protocol (`kixel_net::ALPN = "kixel-00-wip"`): one unified `SETUP` negotiating link identity, cost, priority, a symmetric opaque `SETUP` credential slot (supporting both CDN token auth and Kixel bidirectional mutual-`SETUP` LAN peer `Signed<Cert>` links), and supported services with 0 extra round trips; `AUTH` carrying independent multicast `publish`/`subscribe` and unicast `dial`/`accept` prefix grants; `GOAWAY` drain; `PROBE`; the Kixel Route Stream (`ROUTE`, `ROUTE_END`, `DEAD`, `DRAIN`, `CLAIM_START`/`UPDATE`/`END`, `CLAIM_FLOOR`, `CLAIM_REQUEST`, `SYNCED` keyed by `(Path, Identity, Epoch, Service)`); partitioned stream-type and datagram-context dispatch (`0x00..0x0F` link control, `0x10..0x1F` unicast, `0x20..0x2F` MoQ); and codec fuzzers. Strictly semver-additive on published `kixel-net` `0.1.0`.

## Plan

Decided 2026-12-06 (maintainer, `/quest-plan` in [moq-dev/moq#10845](https://github.com/moq-dev/moq/pull/10845)):
- ✅ Single ALPN `kixel-00-wip` with 0 extra RTTs via one unified `SETUP` declaring service capabilities and partitioned stream-type namespaces (`0x00..0x0F` Kixel link control, `0x10..0x1F` Kixel unicast `stream`/`datagram`, `0x20..0x2F` MoQ data plane), allowing optimistic first-flight stream opens buffered until peer `SETUP` arrives (rejected: combined ALPNs like `kixel-00+moq-08`, which explode combinatorially across services; nested setups adding a round trip).

Decided 2026-12-21 (maintainer, `/quest-plan` for [#12656](https://github.com/moq-dev/moq/issues/12656)):
- ✅ Land the draft and Rust `rs/kixel-net` link driver additively in `0.22.x` while keeping `@kixel/net` JS in `/quest/0.23/kixel-net/js-kixel-net.md` before `0.23` cuts (rejected: parking Rust `kixel-00-wip` wire work in `0.23`).
- ✅ Carry signed credentials in a symmetric opaque `SETUP` credential slot on `kixel-00-wip` rather than `?auth=` URL query parameters, avoiding URL length and logging exposure while supporting both CDN token auth and bidirectional mutual-`SETUP` peer certificate links (rejected: keeping credentials in URL query parameters).

Steps:
- Write `drafts/draft-lcurley-kixel.md` specifying `kixel-00-wip` framing, `kixel_net::ALPN` (plus matching WebTransport and `qmux-01.kixel-00-wip` WebSocket subprotocol), unified `SETUP` parameters (`Node ID`, `Path` (optional/empty defaulting to `"/"` on raw QUIC so `moq_auth::Request::path` stays populated without an HTTP URL), `Cost`, `Priority`, symmetric opaque `Credential` slot, service capability negotiation), `AUTH` (with independent prefix grant scopes for `publish`/`subscribe` vs `dial`/`accept` so media viewer tokens never implicitly authorize tunnel traffic), `GOAWAY`, `PROBE`, Kixel Route Stream messages keyed by `(Path, Identity, Epoch, Service)` with strict `PROTOCOL_VIOLATION` bounds, and stream-type/datagram-context partitioning across services (`0x00..0x0F` control, `0x10..0x1F` 1:1 tunnels with `0x10` stream and `0x11` reserved for datagram flows, `0x20..0x2F` MoQ).
- Implement `pub const ALPN: &str = "kixel-00-wip"`, the `kixel-00-wip` link driver, codec, bounded optimistic pre-`SETUP` stream buffering, fuzzer targets, and pluggable service dispatch interface in `rs/kixel-net` (supporting both routing-node mode and non-forwarding edge/claims-only mode).
- Specify how the protocol grows, as moq-lite does: an unknown `SETUP` parameter is ignored, and an unknown stream type resets only that stream. Later layers such as signing and relays with less trust depend on it.
- Keep the credential slot opaque: what a credential signs is up to whoever makes and checks it. So each end can tie one to its connection, ask for the credential once the handshake is done, and give both ends the dialed host, the path, and the server certificate where the transport exposes it. Browsers expose no server certificate, and a server on raw QUIC learns the path only from the client's `SETUP`.
- Keep all `rs/kixel-net` changes strictly semver-additive against published `kixel-net` `0.1.0` (`just api-diff --deny`): `kixel_net::route::node::Attr` is not `#[non_exhaustive]`, so implement `Service`-scoped claims additively (for example, parameterizing `route::Router` over a `(Service, Identity)` key or adding a sibling multi-service router/node wrapper without altering existing `route::node::Attr` or `route::node::Node` signatures; [lite-08-and-defaults](/quest/0.23/kixel-net/lite-08-and-defaults.md) cleans this up once `0.23` opens `phase = "breaking"`).
- Add Rust<->Rust link integration tests and codec fuzz tests exercising 0-extra-RTT optimistic stream opening, symmetric opaque `SETUP` credentials, `SETUP` `Path`, `AUTH` re-grants and narrowing, `DEAD`/`DRAIN`, `Service`-scoped claim isolation, and malformed input bounds. Run `just check`, `just drafts check`, and `just api-diff --deny --changed=origin/main`.

Public API: additive `kixel_net::ALPN` and link client/server/service-registration/service-routing APIs in `rs/kixel-net`. Wire: new unpublished `kixel-00-wip` ALPN and protocol draft (`drafts/draft-lcurley-kixel.md`).

## Related

- [Implement @kixel/net and @moq/net over kixel-00-wip in JS](/quest/0.23/kixel-net/js-kixel-net.md) - `0.23` JS counterpart preserving Cross-Package Sync before `0.23` cuts
- [kixel-net requirements for Kixel actions](https://github.com/moq-dev/moq/issues/12656) - downstream requirements for symmetric opaque `SETUP` credentials and `(Path, Identity, Epoch, Service)` routing
