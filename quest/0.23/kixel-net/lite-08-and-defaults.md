# [M] Enable kixel-00-wip by default in moq-relay and run mixed-cluster acceptance

## Goal

`rs/moq-relay` flips its `[kixel]` config default to enabled (cluster peer dials offering `kixel-00-wip` first with `moq-lite-07` fallback; edge listeners accepting `kixel-00-wip`, `moq-lite-08-wip`, `moq-lite-07`, and `moq-transport` on the same port), `rs/moq-net` bridges `moq-lite-08-wip` edge sessions into `kixel_net::route::Node` while retaining the `moq-lite-07` routing bridge permanently, `#13406`'s `KNOWN` and `Tables::ringed` carve-outs are deleted under default config, and mixed `0.22 <-> 0.23` cluster acceptance passes across Rust and JS.

Non-goals: removing frame sizes from metadata APIs and serving timing-only metadata from `moq-transcode` (split into [timing-only-metadata.md](/quest/0.23/kixel-net/timing-only-metadata.md)), marking `kixel_net::route::node::Attr` `#[non_exhaustive]` / consolidating `kixel_net::link` `route::Node`s (split into [attr-and-node-cleanup.md](/quest/0.23/kixel-net/attr-and-node-cleanup.md)), or deleting first-party `moq-cluster` ([drop-moq-cluster.md](/quest/0.23/kixel-net/drop-moq-cluster.md)).

## Plan

Decided 2026-12-06 (maintainer, `/quest-plan` in [moq-dev/moq#10845](https://github.com/moq-dev/moq/pull/10845)):
- ✅ Strip relay routing out of `moq-lite-08-wip`, promote `kixel-00-wip` to the default relay cluster link with `moq-lite-07` fallback, and keep `moq-lite-07` wire-identical backed by `kixel_net::route` (rejected: skipping `moq-lite-08` and leaving routing baked into the latest `moq-lite` draft). (The earlier "mark for deletion on the next bump after `0.23`" clause is superseded below.)

Decided 2026-12-24 (maintainer, `/quest-plan` clean-room architecture):
- ✅ Published wire versions are never dropped (`AGENTS.md`); keep the `moq-lite-07` routing bridge permanently instead of marking it as a temporary shim for deletion after `0.23` (superseding the 2026-12-06 deletion mark).

Decided 2026-12-21 (maintainer, `/quest-plan` for [#12656](https://github.com/moq-dev/moq/issues/12656), with Neon advice):
- ✅ Keep `moq-lite-08-wip` and the `[kixel]` default-on flip in `0.23` so default `0.22.x` relays stay on `moq-lite-07` until `kixel-00-wip` freezes and `@kixel/net` JS interop lands (preventing `0.22.x` <-> `0.23` rollout mismatches on evolving `-wip` framing). Keep `kixel-00-wip` out of `moq_net::Version` (`rs/moq-net/src/version.rs` holds MoQ versions including `moq-lite-08-wip` only).

Decided 2026-12-28 (maintainer, `moq-net` Rattle redesign):
- ✅ The `drafts/draft-lcurley-moq-lite.md` / `drafts/draft-lcurley-kixel.md` `moq-lite-08-wip` wire specification (including routing-stripped edge `Announce`, 1-RTT `AUTH_GRANT`, timing-only `Mode::Timing`, unified streaming `SUBSCRIBE` without `FETCH` per the 2026-12-29 unification, and `(key, prev)`) plus the `rs/moq-net` and `js/net` protocol cutovers now land first in [moq-net-redesign](/quest/0.23/moq-net-redesign/README.md).

Split 2026-12-28 (`/quest-plan` parallelism audit): split the JS-Kixel-independent metadata frame-size removal + `moq-transcode` timing-only metadata work into [timing-only-metadata.md](/quest/0.23/kixel-net/timing-only-metadata.md) (closing `#13046`) and `rs/kixel-net` `Attr`/`Node` cleanup into [attr-and-node-cleanup.md](/quest/0.23/kixel-net/attr-and-node-cleanup.md), keeping this quest focused on the `[kixel]` default flip, `#13406`, and mixed-cluster acceptance.

Steps:
- Verify `drafts/draft-lcurley-moq-lite.md`, `rs/moq-net`, and `js/net` already carry the redesigned `moq-lite-08-wip` (routing stripped, 1-RTT `AUTH_GRANT`, timing-only `Mode::Timing`) and permanent `moq-lite-07` routing bridge from [moq-net-redesign](/quest/0.23/moq-net-redesign/README.md), and finish any remaining `startup_rtts.rs` 1-RTT discovery or `AUTH_OK` -> `AUTH_GRANT` quest/doc cleanup.
- Bridge `moq-lite-08-wip` edge sessions into `kixel_net::route::Node` alongside `kixel-00-wip`, `moq-lite-07`, and `moq-transport` in `rs/moq-net`, keeping the `moq-lite-07` routing bridge permanently per `AGENTS.md`'s no-drop published wire version rule.
- Flip `rs/moq-relay`'s `[kixel]` default to enabled (cluster peer dials offering `kixel-00-wip` first with `moq-lite-07` fallback; edge listeners accepting `kixel-00-wip`, `moq-lite-08-wip`, `moq-lite-07`, and `moq-transport` on the same port). Graduate any `_kixel`-gated `moq-tokio` transport-boundary Kixel hooks to their final `0.23` public API if external embedders need them.
- Once `[kixel]` defaults to on so default `fault_schedules` (`rs/moq-relay/tests/integration/fault_schedules/world.rs:429-433`) runs `kixel-00-wip`, delete the `#13406` `KNOWN` entry (`"a routing loop across three relays ends with its routes"` at `rs/moq-relay/tests/integration/fault_schedules.rs:106-109`, merged in [moq-dev/moq#13416](https://github.com/moq-dev/moq/pull/13416)) and the `Tables::ringed` carve-out (`rs/moq-relay/tests/integration/fault_schedules.rs:169-174` and `rs/moq-relay/tests/integration/fault_schedules/world.rs:92-136`), and verify `MOQ_FAULT_SEED=1 MOQ_FAULT_CASE=1365 MOQ_FAULT_CASES=1 just test fault-schedules` passes under default config.
- Verify mixed `0.22` (`moq-lite-07`) <-> `0.23` (`kixel-00-wip` falling back to `moq-lite-07`) relay clusters with multi-hop failover, `moq-lite-08-wip` edge clients, gossip-free regional/manual custom routing over `moq-lite-08-wip`, and Rust<->JS interop. Run `just check`, `just drafts check`, and `just test interop --all`.

Public API: `moq-relay` `[kixel]` default flipped to enabled (`kixel-00-wip` first with `moq-lite-07` fallback), and graduated `moq-tokio` Kixel transport hooks if exposed. Wire: default cluster ALPN promotion to `kixel-00-wip`.

## Required

- [Cut rs/moq-net and rs/moq-wire over to native Rattle core and delete legacy engine](/quest/0.23/moq-net-redesign/cutover-rs.md) - lands the redesigned `moq-lite-08-wip` and `kixel-00-wip` Rust engine and permanent `moq-lite-07` bridge
- [Cut @moq/net (js/net) over to Rattle WasmGC or thin edge client and delete legacy TS mirror](/quest/0.23/moq-net-redesign/cutover-js.md) - lands `@moq/net` `moq-lite-08-wip` support before promoting defaults
- [Wire @moq/net Service::Moq onto @kixel/net over kixel-00-wip](/quest/0.23/kixel-net/js-moq-over-kixel.md) - ensures Rust and JS `@moq/net` / `@kixel/net` interop before promoting defaults

## Closes

- [#13406](https://github.com/moq-dev/moq/issues/13406)

## Related

- [Remove metadata frame sizes and serve timing-only metadata from moq-transcode](/quest/0.23/kixel-net/timing-only-metadata.md) - sibling `0.23` metadata and time-based standby quest split out to run in parallel with JS Kixel
- [Mark kixel_net::route::node::Attr non_exhaustive and settle link route::Node layout](/quest/0.23/kixel-net/attr-and-node-cleanup.md) - sibling `0.23` `kixel-net` breaking cleanup split out to run ahead of Wave 4
