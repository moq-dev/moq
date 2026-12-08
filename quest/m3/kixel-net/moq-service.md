# [L] Run hop-by-hop MoQ as a kixel-00-wip service and strip routing from moq-lite-08-wip

## Goal

MoQ runs hop-by-hop as a multicast and caching service over `kixel-00-wip` links in Rust (`rs/moq-wire`, `rs/moq-net`, and `rs/moq-relay`, preserving full 1-to-N fan-out, group caching, demand folding, prioritization, and `Front`/`resume` splicing across `kixel_net::route::Node`), while `moq-lite-08-wip` removes relay routing messages (`ROUTE`, `ROUTE_END`, `DEAD`, `DRAIN`, `ANNOUNCE_FLOOR`, `Marked`, `Chain`, and `Node` in `SUBSCRIBE`) in both Rust and JS (`@moq/net`) to become a clean edge pub/sub protocol. `moq-lite-07` remains byte-for-byte compatible as a `0.23` rollout bridge sharing the same `kixel_net::route::Node` so `0.22` and `0.23` relays interoperate side-by-side.

Non-goals: running MoQ over `kixel-00-wip` in JS `@moq/net` (browsers speak `moq-lite-08-wip` for MoQ; `@kixel/net` covers unicast only).

## Plan

Decided 2026-12-06 (maintainer, `/quest-plan`):
- ✅ Register MoQ as a hop-by-hop service on `kixel-00-wip` (not an end-to-end tunnel below MoQ, which would break fan-out and caching), strip relay routing out of `moq-lite-08-wip`, and keep `moq-lite-07` wire-identical as a one-release migration shim backed by `kixel_net::route` (marked for deletion on the next bump after `0.23`) (rejected: skipping `moq-lite-08`; running MoQ end-to-end through an opaque Kixel tunnel).
- ✅ Wire work targets `0.23` in `m3` (gated on `version.json` `phase = "wire"`).

Decided 2026-12-07 (maintainer, `/quest-plan`):
- ✅ Drop JS `@moq/net`-over-`kixel-00-wip` (browsers use `moq-lite-08-wip`, avoiding a second JS MoQ session driver; keep `moq-lite-08-wip` Rust+JS parity), order this quest after [moq-wire-crate](/quest/m3/moq-wire-crate.md) so wire edits land cleanly in `rs/moq-wire` + `rs/kixel-wire` without colliding on `rs/moq-net/src/lite/`, keep `moq-relay` free of negotiated-version branching behind a unified link-dispatch seam, and add an explicit `phase = "wire"` gate (rejected: keeping JS `@moq/net`-over-`kixel-00-wip`).

Steps:
- Register the MoQ data-plane stream types (`SUBSCRIBE`, `TRACK`, `TRACKS`, `GROUP`, `DATAGRAMS`, carrying Kixel's `Node`/`Identity` routing metadata) as a service on `rs/kixel-wire` links from `rs/moq-wire`, plugging `kixel_net::route::Node` into `moq-net`'s pluggable routing interface from `single-session.md`. MoQ over `kixel-00-wip` reuses Kixel's `SETUP`, `AUTH`, `GOAWAY`, `PROBE`, and Route Stream with zero duplicate handshakes, while custom non-Kixel routers run hop-by-hop MoQ directly over plain `moq-lite-08-wip` links with no gossip.
- Update `drafts/draft-lcurley-moq-lite.md`, `rs/moq-wire`, and `js/net` (`@moq/net`) to add `moq-lite-08-wip` without relay routing messages (`ROUTE`, `ROUTE_END`, `DEAD`, `DRAIN`, `ANNOUNCE_FLOOR`, `Marked`, `Chain`, or `Node` fields): edge discovery and pub/sub only.
- Implement protocol-agnostic bridging of plain MoQ edge sessions (`moq-lite-08-wip`, `moq-lite-07`, and `moq-transport`) into `kixel_net::route::Node` inside `rs/moq-wire` (never branching on negotiated wire version outside `moq-wire`/`moq-net`, per `AGENTS.md`). Clearly mark the `moq-lite-07` routing bridge as a temporary `0.22`->`0.23` migration shim.
- Update `rs/moq-relay` to configure offered/accepted ALPNs (cluster peer dials offering `kixel-00-wip` first with `moq-lite-07` fallback; edge listeners accepting `kixel-00-wip`, `moq-lite-08-wip`, `moq-lite-07`, and `moq-transport` on the same port) and hand accepted links to the unified dispatch seam without branching on ALPN inside `moq-relay`.
- Keep `draft-lcurley-moq-ietf` (`lite/ietf.rs` moved into `rs/moq-wire`) working across `kixel-00-wip` MoQ relay hops so IETF `moq-transport` tracks keep object IDs, properties, and `END_OF_GROUP` intact across Kixel relays.
- Verify mixed `0.22` (`moq-lite-07`) <-> `0.23` (`kixel-00-wip`) clusters, `moq-lite-08-wip` edge clients, and Rust<->JS interop. Run `just check`, `just drafts check`, and `just test interop --all`.

Public API: `moq-wire` Kixel service registration APIs and `moq-relay` default cluster ALPN selection (`kixel-00-wip` with `moq-lite-07` fallback). Wire: `moq-lite-08-wip` (Rust + JS) and MoQ service framing on `kixel-00-wip` (wire phase).

## Waiting

- Maintainer: open `version.json` `phase = "wire"` (verify `version.json` reports `"phase": "wire"`).

## Required

- [Single-session moq-net](/quest/m3/kixel-net/single-session.md) - decouples MoQ sessions from mesh routing
- [Move wire protocols into moq-wire](/quest/m3/moq-wire-crate.md) - moves `lite/` and `ietf/` into `rs/moq-wire` before adding `moq-lite-08-wip` and Kixel service wiring
- [kixel-00-wip link protocol](/quest/m3/kixel-net/wire.md) - provides the `rs/kixel-wire` link, Route Stream, and service dispatch

## Related

- [The moq.pro mesh runs lite-07](/quest/m5/lite07-mesh.md) - `0.22` rollout baseline that the `moq-lite-07` shim bridges from
