# [XL] Run hop-by-hop MoQ as a kixel-00-wip service and strip routing from moq-lite-08-wip

## Goal

MoQ runs hop-by-hop as a multicast and caching service over `kixel-00-wip` links in `rs/moq-net`, `js/net` (`@moq/net`), and `rs/moq-relay` (preserving full 1-to-N fan-out, group caching, demand folding, prioritization, and `Front`/`resume` splicing across `kixel_net::route::Node`), while `moq-lite-08-wip` removes relay routing messages (`ROUTE`, `ROUTE_END`, `DEAD`, `DRAIN`, `ANNOUNCE_FLOOR`, `Marked`, `Chain`, and `Node` in `SUBSCRIBE`) to become a clean edge pub/sub protocol. `moq-lite-07` remains byte-for-byte compatible as a `0.23` rollout bridge sharing the same `kixel_net::route::Node` so `0.22` and `0.23` relays interoperate side-by-side.

## Plan

Decided 2026-12-06 (maintainer, `/quest-plan`):
- ✅ Register MoQ as a hop-by-hop service on `kixel-00-wip` (not an end-to-end tunnel below MoQ, which would break fan-out and caching), strip relay routing out of `moq-lite-08-wip`, and keep `moq-lite-07` wire-identical as a one-release migration shim backed by `kixel_net::route` (marked for deletion on the next bump after `0.23`) (rejected: skipping `moq-lite-08` and leaving routing baked into the latest `moq-lite` draft; running MoQ end-to-end through an opaque Kixel tunnel).
- ✅ Wire work targets `0.23` in `m3` (gated on `version.json` `phase = "wire"` after the `0.22.0` post-cut re-split).

Steps:
- Register the MoQ data-plane stream types (`SUBSCRIBE`, `TRACK`, `TRACKS`, `GROUP`, `DATAGRAMS`, carrying Kixel's `Node`/`Identity` routing metadata) as a service on `kixel-00-wip` links in `rs/moq-net` and `js/net` (`@moq/net` consuming `@kixel/net`), using `kixel_net::route::Node` through [pluggable routing](/quest/0.22.x/pluggable-routing.md). MoQ over `kixel-00-wip` reuses Kixel's `SETUP`, `AUTH`, `GOAWAY`, `PROBE`, and Route Stream with zero duplicate handshakes, while custom non-Kixel routers can still run hop-by-hop MoQ directly over plain `moq-lite-08-wip` links with no gossip.
- Update `drafts/draft-lcurley-moq-lite.md`, `rs/moq-net`, and `js/net` to add `moq-lite-08-wip` without relay routing messages (`ROUTE`, `ROUTE_END`, `DEAD`, `DRAIN`, `ANNOUNCE_FLOOR`, `Marked`, `Chain`, or `Node` fields): edge discovery and pub/sub only.
- Implement protocol-agnostic bridging of plain MoQ edge sessions (`moq-lite-08-wip`, `moq-lite-07`, and `moq-transport`) into `kixel_net::route::Node` inside `rs/moq-net` (never branching on negotiated wire version outside `moq-net`, per `AGENTS.md`). Clearly mark the `moq-lite-07` routing bridge as a temporary `0.22`->`0.23` migration shim.
- Update `rs/moq-relay` only to configure offered/accepted ALPNs (cluster peer dials offering `kixel-00-wip` first with `moq-lite-07` fallback; edge listeners accepting `kixel-00-wip`, `moq-lite-08-wip`, `moq-lite-07`, and `moq-transport` on the same port) and pass sessions into `moq-net`.
- Keep `rs/moq-net/src/lite/ietf.rs` (`draft-lcurley-moq-ietf`) working across `kixel-00-wip` MoQ relay hops so IETF `moq-transport` tracks keep object IDs, properties, and `END_OF_GROUP` intact across Kixel relays.
- Verify mixed `0.22` (`moq-lite-07`) <-> `0.23` (`kixel-00-wip`) clusters, `moq-lite-08-wip` edge clients, and Rust<->JS interop. Run `just check`, `just drafts check`, and `just test interop --all`.

Public API: `moq-net` Kixel service registration APIs and `moq-relay` default cluster ALPN selection (`kixel-00-wip` with `moq-lite-07` fallback). Wire: `moq-lite-08-wip` and MoQ service framing on `kixel-00-wip` (wire phase).

## Required

- [Pluggable routing](/quest/0.22.x/pluggable-routing.md) - lets the MoQ service select routes with or without mesh gossip
- [kixel-00-wip link protocol](/quest/m3/kixel-net/wire.md) - provides the `kixel-00-wip` link, Route Stream, and service dispatch

## Related

- [The moq.pro mesh runs lite-07](/quest/parked/lite07-mesh.md) - `0.22` rollout baseline that the `moq-lite-07` shim bridges from
