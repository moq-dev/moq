# [L] Add moq-lite-08-wip and enable kixel-00-wip by default in moq-relay

## Goal

`drafts/draft-lcurley-moq-lite.md`, `rs/moq-net`, and `js/net` (`@moq/net`) add `moq-lite-08-wip` with relay routing messages (`ROUTE`, `ROUTE_END`, `DEAD`, `DRAIN`, `ANNOUNCE_FLOOR`, `Marked`, `Chain`, and `Node` in `SUBSCRIBE`) stripped out so `moq-lite` becomes a clean edge pub/sub protocol. `rs/moq-relay` flips its `[kixel]` config default to enabled (cluster peer dials offering `kixel-00-wip` first with `moq-lite-07` fallback; edge listeners accepting `kixel-00-wip`, `moq-lite-08-wip`, `moq-lite-07`, and `moq-transport` on the same port), and `rs/moq-net` marks the `moq-lite-07` routing bridge as a temporary `0.22` -> `0.23` migration shim so `0.22` and `0.23` relays interoperate side-by-side.

## Plan

Decided 2026-12-06 (maintainer, `/quest-plan` in [moq-dev/moq#10845](https://github.com/moq-dev/moq/pull/10845)):
- ✅ Strip relay routing out of `moq-lite-08-wip`, promote `kixel-00-wip` to the default relay cluster link with `moq-lite-07` fallback, and keep `moq-lite-07` wire-identical as a one-release migration shim backed by `kixel_net::route` (marked for deletion on the next bump after `0.23`) (rejected: skipping `moq-lite-08` and leaving routing baked into the latest `moq-lite` draft).

Decided 2026-12-21 (maintainer, `/quest-plan` for [#12656](https://github.com/moq-dev/moq/issues/12656), with Neon advice):
- ✅ Keep `moq-lite-08-wip` and the `[kixel]` default-on flip in `0.23` so default `0.22.x` relays stay on `moq-lite-07` until `kixel-00-wip` freezes and `@kixel/net` JS interop lands (preventing `0.22.x` <-> `0.23` rollout mismatches on evolving `-wip` framing). Keep `kixel-00-wip` out of `moq_net::Version` (`rs/moq-net/src/version.rs` holds MoQ versions including `moq-lite-08-wip` only).

Steps:
- Extend the opt-in `moq-lite-08-wip`, which [moq-dev/moq#12414](https://github.com/moq-dev/moq/pull/12414) added for timestamp-only metadata, in `drafts/draft-lcurley-moq-lite.md`, `rs/moq-net`, and `js/net` to drop relay routing messages (`ROUTE`, `ROUTE_END`, `DEAD`, `DRAIN`, `ANNOUNCE_FLOOR`, `Marked`, `Chain`, or `Node` fields): edge discovery and pub/sub only. Custom non-Kixel routers using `moq-net`'s pluggable routing (landed in [moq-dev/moq#12742](https://github.com/moq-dev/moq/pull/12742)) can still run hop-by-hop MoQ directly over plain `moq-lite-08-wip` links with zero gossip.
- Bridge `moq-lite-08-wip` edge sessions into `kixel_net::route::Node` alongside `kixel-00-wip`, `moq-lite-07`, and `moq-transport` in `rs/moq-net`, and clearly mark the `moq-lite-07` routing bridge as a temporary `0.22` -> `0.23` migration shim for deletion on the next bump after `0.23`.
- Clean up the `0.22.x` additive `kixel-net` routing workaround now that `phase = "breaking"` is open: mark `kixel_net::route::node::Attr` `#[non_exhaustive]` and decide whether [`kixel_net::link`](/rs/kixel-net/src/link/mod.rs) keeps one `route::Node` per service or folds them into one service-keyed `Node`.
- Flip `rs/moq-relay`'s `[kixel]` default to enabled (cluster peer dials offering `kixel-00-wip` first with `moq-lite-07` fallback; edge listeners accepting `kixel-00-wip`, `moq-lite-08-wip`, `moq-lite-07`, and `moq-transport` on the same port). Graduate any `_relay`-gated `moq-tokio` transport-boundary Kixel hooks to their final `0.23` public API if external embedders need them.
- Verify mixed `0.22` (`moq-lite-07`) <-> `0.23` (`kixel-00-wip` falling back to `moq-lite-07`) relay clusters with multi-hop failover, `moq-lite-08-wip` edge clients, gossip-free regional/manual custom routing over `moq-lite-08-wip`, and Rust<->JS interop. Run `just check`, `just drafts check`, and `just test interop --all`.

Public API: `moq-relay` `[kixel]` default flipped to enabled (`kixel-00-wip` first with `moq-lite-07` fallback), `moq-net` / `@moq/net` `moq-lite-08-wip` version support, `#[non_exhaustive]` `kixel_net::route::node::Attr` + consolidated multi-service `route::Node`, and graduated `moq-tokio` Kixel transport hooks if exposed. Wire: new `moq-lite-08-wip` draft and default cluster ALPN promotion to `kixel-00-wip`.

## Required

- [Run hop-by-hop MoQ as a kixel-00-wip service on opt-in 0.22.x relays](/quest/0.22.x/kixel-net/moq-service.md) - provides the `kixel-00-wip` MoQ service and `[kixel]` relay plumbing
- [Add timing-only metadata reader to libmoq and moq-ffi bindings](/quest/0.22.x/bindings-timing-metadata-reader.md) - gives binding metadata readers an optional-size timing reader before `moq-lite-08-wip` becomes a default
- [Implement @kixel/net and @moq/net over kixel-00-wip in JS](/quest/0.23/kixel-net/js-kixel-net.md) - ensures Rust and JS `@moq/net` / `@kixel/net` interop before promoting defaults

## Related

- [The moq.pro mesh runs lite-07](/quest/parked/lite07-mesh.md) - `0.22` rollout baseline that the `moq-lite-07` shim bridges from
