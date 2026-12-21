# [L] Add native stream and datagram unicast forwarding to kixel-net and moq-relay

## Goal

`kixel-net`, `@kixel/net`, and `moq-relay` support native prefix-routed unicast `stream` (1-RTT hop-by-hop QUIC bidi stream splicing with service-scoped `Service::Stream` longest-prefix then route-cost routing, optimistic first-flight request bytes behind a bounded buffer, explicit pre-bytes `ACCEPT` / `REFUSE(code)` verdicts, acceptor metadata carrying full dialed path, matched claim prefix, `DIAL.protocol`, and verified caller provenance, native QUIC backpressure, and clean half-close/reset, with zero MoQ framing or media caching) and unreliable `datagram` forwarding (hop-by-hop QUIC datagrams for UDP tunnels and VPN IP packets), authorized by explicit independent unicast `dial`/`accept` prefix grants (intersected per verb and distinct from broadcast `publish`/`subscribe` grants) and routed through `kixel_net::route::Node`.

## Plan

Decided 2026-12-06 (maintainer, `/quest-plan` in [moq-dev/moq#10845](https://github.com/moq-dev/moq/pull/10845)):
- ✅ Ship native unicast forwarding in `kixel-net`, `@kixel/net`, and `moq-relay` in `0.23` so downstream consumers (`kixel.ai` tunnels, command streams, and future VPNs) stop tunneling TCP/UDP over MoQ tracks and avoid MoQ's live-media paused-credit evictions (rejected: deferring unicast forwarding to `m4`). This decision supersedes both `quest/m3/README.md`'s 2026-11-14 placement of mesh libraries downstream and the `draft-lcurley-moq-socket` rationale in [proxy](/quest/m3/proxy/README.md): unicast lives in `rs/kixel-net` (outside MoQ) and starts in this workspace until `kixel-net` is extracted to its own repository.
- ✅ Keep `stream` and `datagram` as the `kixel-net` wire and API primitive names, reserving `kixel-tcp` and `kixel-udp` for higher-level TCP/UDP proxy layers, because routed streams also carry command stdin/stdout and RPCs and routed datagrams also carry raw IP VPN packets (rejected: naming the wire primitives `kixel-tcp` and `kixel-udp`).
- ✅ Wire work targets `0.23` when `version.json` sets `phase = "breaking"`.

Decided 2026-12-20 (afk, `/quest-afk`, from [#12656](https://github.com/moq-dev/moq/issues/12656)):
- ✅ Fold Kixel action stream requirements into `kixel-00-wip` unicast `stream`: `Service::Stream`-scoped longest-prefix then eligible-cost routing, optimistic first-flight request bytes with bounded buffering and pre-bytes `ACCEPT` / `REFUSE(code)` verdicts (`NO_CAPACITY`, `UNROUTABLE`, `UNAUTHORIZED`, `UNSUPPORTED_PROTOCOL`) distinct from post-accept resets, acceptor metadata with full dialed path, matched claim prefix, `DIAL.protocol`, and verified caller provenance from `Grant.identity` / link ingress node identity, plus independent `dial`/`accept` grants intersected per verb (rejected: keeping Kixel actions on MoQ track emulation; adding a separate action-only wire service).
- ✅ Defer equal-cost random/power-of-two-choices tie-breaking (U2) and automatic relay-side rerouting on `NO_CAPACITY` past MVP (rejected: blocking initial unicast `stream` delivery on pooled-action load balancing).

Steps:
- Specify the `stream` (`DIAL(path, node?, identity?, protocol)` bidi stream, optimistic first-flight bytes with bounded buffer, explicit pre-bytes `ACCEPT` / `REFUSE(code)` verdict on the response half with structured refusal codes `NO_CAPACITY`, `UNROUTABLE`, `UNAUTHORIZED`, `UNSUPPORTED_PROTOCOL` distinct from post-accept resets, and splice/reset semantics) and `datagram` (flow/prefix-addressed unreliable datagram forwarding) service extensions in `drafts/draft-lcurley-kixel.md`, gated by explicit unicast `dial` and `accept` prefix grants in `kixel_net::auth::Grant` and `moq_auth::Grant` (intersected per verb and never inheriting from MoQ `publish` or `subscribe` grants, so read-only media viewer tokens cannot dial or accept unicast streams or datagrams).
- Implement `stream` routing strictly over `Service::Stream` claims (longest-prefix match, then eligible route cost), dial/accept/hop-by-hop splice, and `datagram` send/recv/forward in `rs/kixel-net`, bounded per session/peer so a slow unicast stream exerts QUIC stream backpressure without stalling unrelated streams or shedding bytes through a media cache. Surface full dialed path, matched claim prefix, `DIAL.protocol` (allowing pre-accept refusal on unsupported protocol), and verified caller provenance (from `Grant.identity` or link-stamped ingress node identity) on `accept()`.
- Implement edge `stream` (including pre-bytes `ACCEPT`/`REFUSE` and acceptor metadata) and `datagram` APIs in `js/kixel-net` (`@kixel/net`).
- Wire `stream` and `datagram` forwarding into `rs/moq-relay` under the explicit `dial`/`accept` grants (validating caller `dial` against full `DIAL.path`, acceptor `accept` against the claimed prefix, stamping verified caller provenance from `moq_auth::Grant.identity`, no bypass of grant boundaries, and configurable/opt-in limits for concurrent streams and datagram flows).
- Add multi-hop integration tests (including negative auth tests proving a `subscribe`-only or `publish`-only media token is refused for `stream` and `datagram`, pre-bytes `REFUSE(code)` vs post-accept reset tests, matched claim prefix and verified caller provenance checks, and longest-prefix `Service::Stream` routing tests) and benchmarks comparing 2-hop `kixel-net` `stream` setup latency (1 RTT with optimistic first flight), throughput, and concurrent slow bulk streams (verifying zero eviction across N concurrent streams under bufferbloat) plus unreliable `datagram` forwarding and Rust<->JS interop. Run `just check`, `just drafts check`, and `just test interop --all`.

Public API: `kixel-net` and `@kixel/net` `stream`/`datagram` dial, pre-bytes `ACCEPT`/`REFUSE(code)`, and accept metadata APIs, explicit `dial`/`accept` grant fields in `kixel_net::auth::Grant` and `moq_auth::Grant`, and `moq-relay` forwarding limits/config. Wire: `stream` (including `ACCEPT`/`REFUSE(code)` verdicts and caller provenance) and `datagram` service framing on `kixel-00-wip`.

## Required

- [kixel-00-wip link protocol](/quest/0.23/kixel-net/wire.md) - provides the `kixel-00-wip` link, unified auth grants (`dial`/`accept`/`identity`), opaque `SETUP` credentials, and service dispatch

## Related

- [Delete the proxied streams epic](/quest/m3/proxy/README.md) - earlier MoQ-layer `PROXY` design whose `moq-socket` rationale this supersedes in `kixel-net`
- [Report opaque grant-supplied publisher IDs per live broadcast path](/quest/0.23/stats-grant-publisher-id.md) - adds `Grant.publisher` on `moq_auth::Grant` for media stats (distinct from verified caller `Grant.identity` stamped on `DIAL`)

## Closes

- [#12656](https://github.com/moq-dev/moq/issues/12656)
