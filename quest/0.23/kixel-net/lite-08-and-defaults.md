# [L] Add moq-lite-08-wip and enable kixel-00-wip by default in moq-relay

## Goal

`drafts/draft-lcurley-moq-lite.md`, `rs/moq-net`, and `js/net` (`@moq/net`) add `moq-lite-08-wip` with relay routing messages (`ROUTE`, `ROUTE_END`, `DEAD`, `DRAIN`, `ANNOUNCE_FLOOR`, `Marked`, `Chain`, and `Node` in `SUBSCRIBE`) stripped out so `moq-lite` becomes a clean edge pub/sub protocol. `rs/moq-relay` flips its `[kixel]` config default to enabled (cluster peer dials offering `kixel-00-wip` first with `moq-lite-07` fallback; edge listeners accepting `kixel-00-wip`, `moq-lite-08-wip`, `moq-lite-07`, and `moq-transport` on the same port), and `rs/moq-net` marks the `moq-lite-07` routing bridge as a temporary `0.22` -> `0.23` migration shim so `0.22` and `0.23` relays interoperate side-by-side.

## Plan

Decided 2026-12-06 (maintainer, `/quest-plan` in [moq-dev/moq#10845](https://github.com/moq-dev/moq/pull/10845)):
- ✅ Strip relay routing out of `moq-lite-08-wip`, promote `kixel-00-wip` to the default relay cluster link with `moq-lite-07` fallback, and keep `moq-lite-07` wire-identical as a one-release migration shim backed by `kixel_net::route` (marked for deletion on the next bump after `0.23`) (rejected: skipping `moq-lite-08` and leaving routing baked into the latest `moq-lite` draft).

Decided 2026-12-21 (maintainer, `/quest-plan` for [#12656](https://github.com/moq-dev/moq/issues/12656), with Neon advice):
- ✅ Keep `moq-lite-08-wip` and the `[kixel]` default-on flip in `0.23` so default `0.22.x` relays stay on `moq-lite-07` until `kixel-00-wip` freezes and `@kixel/net` JS interop lands (preventing `0.22.x` <-> `0.23` rollout mismatches on evolving `-wip` framing). Keep `kixel-00-wip` out of `moq_net::Version` (`rs/moq-net/src/version.rs` holds MoQ versions including `moq-lite-08-wip` only).

Steps:
- Add opt-in `moq-lite-08-wip` in `drafts/draft-lcurley-moq-lite.md`, `rs/moq-net`, and `js/net` with relay routing messages (`ROUTE`, `ROUTE_END`, `DEAD`, `DRAIN`, `ANNOUNCE_FLOOR`, `Marked`, `Chain`, or `Node` fields) stripped out: edge discovery and pub/sub only (custom non-Kixel routers can attach via [pluggable-routing](/quest/0.23/pluggable-routing.md) once that lands; `#12414` and `#12742` were reverted from `0.22.x` in [moq-dev/moq#13279](https://github.com/moq-dev/moq/pull/13279)). If `moq-lite-08-wip` carries timestamp-only metadata without exact plain byte sizes, expose optional sizes (`size: Option<u64>`) across `moq-net`, JS, and `moq-ffi`/`libmoq` metadata readers in the same PR so bindings never silently pull payloads when only timestamps are requested.
- Bridge `moq-lite-08-wip` edge sessions into `kixel_net::route::Node` alongside `kixel-00-wip`, `moq-lite-07`, and `moq-transport` in `rs/moq-net`, and clearly mark the `moq-lite-07` routing bridge as a temporary `0.22` -> `0.23` migration shim for deletion on the next bump after `0.23`.
- Clean up the `0.22.x` additive `kixel-net` routing workaround now that `phase = "breaking"` is open: mark `kixel_net::route::node::Attr` `#[non_exhaustive]` and decide whether [`kixel_net::link`](/rs/kixel-net/src/link/mod.rs) keeps one `route::Node` per service or folds them into one service-keyed `Node`.
- Flip `rs/moq-relay`'s `[kixel]` default to enabled (cluster peer dials offering `kixel-00-wip` first with `moq-lite-07` fallback; edge listeners accepting `kixel-00-wip`, `moq-lite-08-wip`, `moq-lite-07`, and `moq-transport` on the same port). Graduate any `_relay`-gated `moq-tokio` transport-boundary Kixel hooks to their final `0.23` public API if external embedders need them.
- Once `[kixel]` defaults to on so default `fault_schedules` (`rs/moq-relay/tests/integration/fault_schedules/world.rs:429-433`) runs `kixel-00-wip`, delete the `#13406` `KNOWN` entry (`"a routing loop across three relays ends with its routes"` at `rs/moq-relay/tests/integration/fault_schedules.rs:106-109`, merged in [moq-dev/moq#13416](https://github.com/moq-dev/moq/pull/13416)) and the `Tables::ringed` carve-out (`rs/moq-relay/tests/integration/fault_schedules.rs:169-174` and `rs/moq-relay/tests/integration/fault_schedules/world.rs:92-136`), and verify `MOQ_FAULT_SEED=1 MOQ_FAULT_CASE=1365 MOQ_FAULT_CASES=1 just test fault-schedules` passes under default config.
- Verify mixed `0.22` (`moq-lite-07`) <-> `0.23` (`kixel-00-wip` falling back to `moq-lite-07`) relay clusters with multi-hop failover, `moq-lite-08-wip` edge clients, gossip-free regional/manual custom routing over `moq-lite-08-wip`, and Rust<->JS interop. Run `just check`, `just drafts check`, and `just test interop --all`.

Public API: `moq-relay` `[kixel]` default flipped to enabled (`kixel-00-wip` first with `moq-lite-07` fallback), `moq-net` / `@moq/net` `moq-lite-08-wip` version support, `#[non_exhaustive]` `kixel_net::route::node::Attr` + consolidated multi-service `route::Node`, and graduated `moq-tokio` Kixel transport hooks if exposed. Wire: new `moq-lite-08-wip` draft and default cluster ALPN promotion to `kixel-00-wip`.

## Required

- [Run hop-by-hop MoQ as a kixel-00-wip service on opt-in 0.22.x relays](/quest/0.22.x/kixel-net/moq-service.md) - provides the `kixel-00-wip` MoQ service and `[kixel]` relay plumbing
- [Carry kixel tunnels over the handoff link](/quest/0.22.x/kixel-net/handoff-tunnels.md) - avoids exposing `[handoff]` users to the tunnel-drop gap when `[kixel]` defaults to on
- [Implement @kixel/net and @moq/net over kixel-00-wip in JS](/quest/0.23/kixel-net/js-kixel-net.md) - ensures Rust and JS `@moq/net` / `@kixel/net` interop before promoting defaults

## Closes

- [#13406](https://github.com/moq-dev/moq/issues/13406)

## Related

- [The moq.pro mesh runs lite-07](/quest/parked/lite07-mesh.md) - `0.22` rollout baseline that the `moq-lite-07` shim bridges from
