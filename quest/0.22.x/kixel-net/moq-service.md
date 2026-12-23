# [L] Run hop-by-hop MoQ as a kixel-00-wip service on opt-in 0.22.x relays

## Goal

`rs/moq-net` runs hop-by-hop MoQ (`0x20..0x2F`: `SUBSCRIBE`, `TRACK`, `TRACKS`, `GROUP`, `DATAGRAMS`) as a multicast and caching service over `kixel-00-wip` links (preserving full 1-to-N fan-out, group caching, demand folding, prioritization, `Front`/`resume` splicing across `kixel_net::route::Node`, and `lite/ietf.rs` object fidelity), and `rs/moq-relay` attaches it alongside unicast `Service::Stream` (`0x10..0x1F`) on `[kixel]`-enabled links while keeping `moq_net::Version`, `ALPNS[0] = ALPN_LITE_07`, and default `0.22.x` relay behavior untouched. Bridging `kixel-00-wip`, `moq-lite-07`, and `moq-transport` onto the same `kixel_net::route::Node` lets staging relays serve unified `kixel-00-wip` peers alongside existing `0.22` relays and browser clients.

## Plan

Decided 2026-12-06 (maintainer, `/quest-plan` in [moq-dev/moq#10845](https://github.com/moq-dev/moq/pull/10845)):
- ✅ Register MoQ as a hop-by-hop service on `kixel-00-wip` (not an end-to-end tunnel below MoQ, which would break fan-out and caching), with `moq-net` depending on `kixel-net` and never the reverse (rejected: running MoQ end-to-end through an opaque Kixel tunnel).

Decided 2026-12-21 (maintainer, `/quest-plan` for [#12656](https://github.com/moq-dev/moq/issues/12656), with Neon advice):
- ✅ Ship Rust MoQ-over-`kixel-00-wip` additively in `0.22.x` behind `moq-relay`'s default-off `[kixel]` config without adding `kixel-00-wip` to `moq_net::Version`, while keeping `moq-lite-08-wip`, flipping `[kixel]` default to on, and marking the `moq-lite-07` bridge as a migration shim in [lite-08-and-defaults](/quest/0.23/kixel-net/lite-08-and-defaults.md) (rejected: putting `Draft::Kixel` in `moq_net::Version`; accepting `kixel-00-wip` by default in `0.22.x`; parking Rust MoQ-over-Kixel in `0.23`).

Steps:
- Specify the MoQ data-plane service stream types (`0x20..0x2F`: `SUBSCRIBE`, `TRACK`, `TRACKS`, `GROUP`, `DATAGRAMS`, carrying Kixel `Node`/`Identity` routing metadata) in `drafts/draft-lcurley-kixel.md` (or linked MoQ-over-Kixel section).
- Add additive service registration APIs in `rs/moq-net` (depending on `kixel-net`, never the reverse) that attach hop-by-hop MoQ (`0x20..0x2F`) onto a `kixel-net` link, reusing Kixel's `SETUP`, `AUTH`, `GOAWAY`, `PROBE`, and Route Stream with zero duplicate handshakes and routing directly through `moq-net`'s internal `Origin` / `kixel_net::route::Node` (do not depend on `#12742`'s public `origin::Resolver`, which [moq-dev/moq#13279](https://github.com/moq-dev/moq/pull/13279) reverts and defers to [pluggable-routing](/quest/0.23/pluggable-routing.md)). Have a closing link leave the broadcasts it served behind until another link serves them, as `lite/subscriber/routed.rs` does with `node::Stream::orphan`: `kixel_net::link` finishes the node's stream before its handles hear of the close, so it must take the orphans ahead of time. Keep `rs/moq-net/src/version.rs` (`Version`, `Draft`, `ALPNS`, `Version::ALL`) completely free of `kixel-00-wip`.
- Bridge `kixel-00-wip` MoQ sessions, `moq-lite-07`, and `moq-transport` onto the same `kixel_net::route::Node` / `Origin` inside `rs/moq-net` (never branching on negotiated MoQ wire version outside `moq-net`, per `AGENTS.md`). Keep `rs/moq-net/src/lite/ietf.rs` (`draft-lcurley-moq-ietf`) working across `kixel-00-wip` MoQ relay hops so IETF `moq-transport` tracks preserve object IDs, properties, and `END_OF_GROUP`.
- Attach the MoQ service onto `[kixel]`-enabled `kixel-00-wip` links in `rs/moq-relay` alongside `Service::Stream` so a single `kixel-00-wip` link simultaneously carries MoQ multicast (`0x20..0x2F`) and unicast `stream` (`0x10..0x1F`) under their independent grant scopes (`publish`/`subscribe` vs `dial`/`accept`).
- Add end-to-end integration tests verifying:
  - A unified `kixel-00-wip` link carrying simultaneous MoQ multicast fan-out and slow bulk unicast `stream` transfers (verifying zero media-cache eviction and independent grant enforcement).
  - Mixed `moq-lite-07` <-> `kixel-00-wip` relay bridging and multi-hop failover sharing one `kixel_net::route::Node`, plus `moq-transport` edge interop across a `kixel-00-wip` hop.
  - A broadcast's `Identity`, and each arriving group's start, frame order, and payloads, being the same on every relay, which a signing or encryption layer above MoQ relies on. Paths and timestamps may change, and a relay may skip groups.
  - Default `moq-relay` config (with `[kixel]` disabled) continuing to advertise and dial `moq-lite-07` unchanged.
- Run `just check`, `just drafts check`, `just api-diff --deny --changed=origin/main`, and `just test interop --all`.

Public API: additive `moq-net` Kixel MoQ-service registration APIs (no changes to `moq_net::Version`, `ALPNS`, `Versions::default()`, or default `moq-relay` behavior). Wire: MoQ service framing (`0x20..0x2F`) on unpublished `kixel-00-wip`.

## Required

- [Native Service::Stream unicast forwarding](/quest/0.22.x/kixel-net/unicast-stream.md) - provides the `kixel-00-wip` link, transport-boundary `[kixel]` relay plumbing, and unicast `Service::Stream`

## Related

- [Add moq-lite-08-wip and enable kixel-00-wip by default](/quest/0.23/kixel-net/lite-08-and-defaults.md) - `0.23` follow-on stripping routing from `moq-lite-08-wip` and flipping `[kixel]` default to on
- [Implement @kixel/net and @moq/net over kixel-00-wip in JS](/quest/0.23/kixel-net/js-kixel-net.md) - `0.23` JS counterpart
- [The moq.pro mesh runs lite-07](/quest/parked/lite07-mesh.md) - `0.22` rollout baseline bridged alongside `kixel-00-wip`

## Closes

- [#12656](https://github.com/moq-dev/moq/issues/12656)
