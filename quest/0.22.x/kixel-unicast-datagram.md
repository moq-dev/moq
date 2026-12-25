# [M] Add Service::Datagram unicast forwarding to kixel-net and opt-in moq-relay

## Goal

`drafts/draft-lcurley-kixel.md`, `rs/kixel-net`, `rs/moq-tokio`, and `rs/moq-relay` (behind the opt-in, default-off `[kixel]` config section) support native prefix-routed unreliable 1:1 datagram tunneling (`Service::Datagram`, stream type `0x11 DIAL_DATAGRAM`) over `kixel-00-wip` (hop-by-hop QUIC datagrams for UDP tunnels and VPN IP packets), gated by explicit `dial`/`accept` prefix grants and bounded by `[kixel]` datagram flow limits in `moq-relay`. Explicitly scoped as a 1:1 point-to-point tunnel/proxy primitive alongside `0x10 DIAL` (stream); unreliable workloads needing multi-consumer fan-out use MoQ datagram tracks instead. Non-goals: `@kixel/net` JS datagram APIs and Rust<->JS interop (owned by [unicast-datagram.md](/quest/0.23/kixel-net/unicast-datagram.md) in `0.23`), or changing default `moq-relay` behavior (`[kixel] enabled = false`).

## Plan

Decided 2026-12-06 (maintainer, `/quest-plan` in [moq-dev/moq#10845](https://github.com/moq-dev/moq/pull/10845)):
- ✅ Ship native unicast `datagram` forwarding in `kixel-net`, `@kixel/net`, and `moq-relay`, keeping `datagram` as the wire and API primitive name (reserving `kixel-udp` for higher-level UDP proxy layers) so routed datagrams also carry raw IP VPN packets (rejected: naming the wire primitive `kixel-udp`; deferring datagrams past `0.23`).

Decided 2026-12-21 (maintainer, `/quest-plan` for [#12656](https://github.com/moq-dev/moq/issues/12656), with Neon advice):
- ✅ Use a dedicated stream type `0x11 DIAL_DATAGRAM` (control/flow-binding stream allocating `Flow ID` / context ID and max datagram size, with payloads on QUIC `DATAGRAM` frames), sharing the routing/metadata header struct with `0x10 DIAL` and carrying higher-level protocols (`udp`, `ip`, etc.) in `protocol` metadata (rejected: merging into `0x10` with a transport/IP-protocol enum).

Decided 2026-12-25 (maintainer):
- ✅ Split the additive `kixel-00-wip` Rust MVP of `Service::Datagram` (`rs/kixel-net`, `rs/moq-tokio`, opt-in `[kixel]` `rs/moq-relay`, `drafts/draft-lcurley-kixel.md`) into `0.22.x` alongside the N:1 push MVP and 1:1 stream balancing (mirroring `Service::Stream` in [moq-dev/moq#13303](https://github.com/moq-dev/moq/pull/13303)), leaving `@kixel/net` JS datagrams and Rust<->JS interop in [unicast-datagram.md](/quest/0.23/kixel-net/unicast-datagram.md) (rejected: holding the Rust `Service::Datagram` MVP on `0.23`'s `@kixel/net` JS quest).

Steps:
- Specify `Service::Datagram` (`0x11 DIAL_DATAGRAM` flow-binding bidi control stream allocating `Flow ID` and max datagram size with `ACCEPT`/`REFUSE(code)` verdicts, plus `[context = 0x11, flow_id, payload]` QUIC `DATAGRAM` framing under `Service::Datagram`'s `0x11` context, sharing the routing/metadata header, metadata rules, and live grant narrowing rules from `0x10 DIAL`) in `drafts/draft-lcurley-kixel.md`, gated by explicit `dial` and `accept` prefix grants (never reusing `publish` or `subscribe`).
- Implement `Service::Datagram` claim routing, send/recv, and hop-by-hop forwarding in `rs/kixel-net` (reusing `Node::poll_route` and `stream::Metadata`, `#[cfg(feature = "_kixel")]`) with per-session flow bounds so datagram bursts never starve link control or MoQ traffic.
- Wire `Service::Datagram` attachment into `rs/moq-tokio` (`moq_tokio::link::Services`) and forwarding + configurable `[kixel]` flow limits into `rs/moq-relay` (`rs/moq-relay/src/kixel.rs`) under explicit `dial`/`accept` grants (leaving default `[kixel] enabled = false` behavior unchanged).
- Add multi-hop integration tests (including negative auth tests proving `publish`/`subscribe`-only tokens are refused for `datagram` and live grant narrowing closes active flows) and 2-hop datagram throughput/loss benchmarks under bufferbloat. Run `just check`, `just drafts check`, and `just api-diff --deny --changed=origin/main`.

Public API: `#[cfg(feature = "_kixel")]` `kixel-net` `Service::Datagram` APIs, additive `moq_tokio::link::Services` datagram attachment, and additive opt-in `[kixel]` datagram flow limits in `moq-relay`. Wire: `Service::Datagram` framing (`0x11 DIAL_DATAGRAM` + datagram contexts) on unpublished `kixel-00-wip`.

## Related

- [Add Service::Datagram unicast forwarding to @kixel/net in JS](/quest/0.23/kixel-net/unicast-datagram.md) - `0.23` JS `@kixel/net` counterpart and Rust<->JS interop
- [Add U2 equal-cost Service::Stream balancing and NO_CAPACITY rerouting](/quest/0.22.x/kixel-unicast-balancing.md) - sibling `0.22.x` 1:1 unicast quest
