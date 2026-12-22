# [M] Add Service::Datagram unicast forwarding to kixel-net, @kixel/net, and moq-relay

## Goal

`rs/kixel-net`, `js/kixel-net` (`@kixel/net`), and `rs/moq-relay` support native prefix-routed unreliable 1:1 datagram tunneling (`Service::Datagram`, stream type `0x11 DIAL_DATAGRAM`) over `kixel-00-wip` (hop-by-hop QUIC datagrams for UDP tunnels and VPN IP packets), gated by explicit `dial`/`accept` prefix grants and bounded by `[kixel]` datagram flow limits in `moq-relay`. Explicitly scoped as a 1:1 point-to-point tunnel/proxy primitive alongside `0x10 DIAL` (stream); unreliable workloads needing multi-consumer fan-out use MoQ datagram tracks instead.

## Plan

Decided 2026-12-06 (maintainer, `/quest-plan` in [moq-dev/moq#10845](https://github.com/moq-dev/moq/pull/10845)):
- ✅ Ship native unicast `datagram` forwarding in `kixel-net`, `@kixel/net`, and `moq-relay` in `0.23`, keeping `datagram` as the wire and API primitive name (reserving `kixel-udp` for higher-level UDP proxy layers) so routed datagrams also carry raw IP VPN packets (rejected: naming the wire primitive `kixel-udp`; deferring datagrams past `0.23`).

Decided 2026-12-21 (maintainer, `/quest-plan` for [#12656](https://github.com/moq-dev/moq/issues/12656), with Neon advice):
- ✅ Keep `Service::Datagram` in `0.23` while shipping `Service::Stream` in `0.22.x` (`unicast-stream.md`), since Kixel `m1` actions need streams only and datagrams wait on tunnels/VPNs.
- ✅ Use a dedicated stream type `0x11 DIAL_DATAGRAM` (control/flow-binding stream allocating `Flow ID` / context ID and max datagram size, with payloads on QUIC `DATAGRAM` frames), sharing the routing/provenance header struct with `0x10 DIAL` and carrying higher-level protocols (`udp`, `ip`, etc.) in `protocol` metadata (rejected: merging into `0x10` with a transport/IP-protocol enum).

Steps:
- Specify `Service::Datagram` (`0x11 DIAL_DATAGRAM` flow-binding control stream allocating `Flow ID` / context ID and max datagram size with `ACCEPT`/`REFUSE(code)` verdicts, plus `[context_id, payload]` QUIC `DATAGRAM` framing in the `0x10..0x1F` tunnel namespace, sharing the routing/provenance header and client-overwrite vs peer-transit `caller` + live grant narrowing rules from `0x10 DIAL`) in `drafts/draft-lcurley-kixel.md`, gated by explicit `dial` and `accept` prefix grants (never reusing `publish` or `subscribe`).
- Implement `Service::Datagram` claim routing, send/recv, and hop-by-hop forwarding in `rs/kixel-net` with per-session flow bounds so datagram bursts never starve link control or MoQ traffic.
- Implement edge `datagram` APIs in `js/kixel-net` (`@kixel/net`).
- Wire `Service::Datagram` forwarding and configurable flow limits into `rs/moq-relay`'s `[kixel]` config under explicit `dial`/`accept` grants.
- Add multi-hop integration tests (including negative auth tests proving `publish`/`subscribe`-only tokens are refused for `datagram`), Rust<->JS interop, and 2-hop datagram throughput/loss benchmarks under bufferbloat. Run `just check`, `just drafts check`, and `just test interop --all`.

Public API: `kixel-net` and `@kixel/net` `Service::Datagram` APIs and `moq-relay` `[kixel]` datagram flow limits. Wire: `Service::Datagram` framing on `kixel-00-wip`.

## Required

- [Native Service::Stream unicast forwarding](/quest/0.22.x/kixel-net/unicast-stream.md) - provides `kixel-00-wip` unicast routing, `[kixel]` relay config, and `dial`/`accept` enforcement
- [Implement @kixel/net and @moq/net over kixel-00-wip in JS](/quest/0.23/kixel-net/js-kixel-net.md) - provides `@kixel/net` for JS `datagram` parity

## Related

- [Delete the proxied streams epic](/quest/m3/proxy/README.md) - earlier MoQ-layer `PROXY` design superseded by `kixel-net` unicast
- [Benchmark coverage](/quest/0.22.x/bench-coverage/README.md) - tracks unicast datagram benchmarks
