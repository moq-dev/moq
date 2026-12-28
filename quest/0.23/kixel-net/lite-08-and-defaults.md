# [L] Add moq-lite-08-wip and enable kixel-00-wip by default in moq-relay

## Goal

`drafts/draft-lcurley-moq-lite.md`, `rs/moq-net`, and `js/net` (`@moq/net`) add `moq-lite-08-wip` with relay routing messages (`ROUTE`, `ROUTE_END`, `DEAD`, `DRAIN`, `ANNOUNCE_FLOOR`, `Marked`, `Chain`, and `Node` in `SUBSCRIBE`) stripped out so `moq-lite` becomes a clean edge pub/sub protocol. `rs/moq-relay` flips its `[kixel]` config default to enabled (cluster peer dials offering `kixel-00-wip` first with `moq-lite-07` fallback; edge listeners accepting `kixel-00-wip`, `moq-lite-08-wip`, `moq-lite-07`, and `moq-transport` on the same port), and `rs/moq-net` retains the `moq-lite-07` routing bridge permanently so published `moq-lite-07` peers and relays continue to interoperate.

## Plan

Decided 2026-12-06 (maintainer, `/quest-plan` in [moq-dev/moq#10845](https://github.com/moq-dev/moq/pull/10845)):
- ✅ Strip relay routing out of `moq-lite-08-wip`, promote `kixel-00-wip` to the default relay cluster link with `moq-lite-07` fallback, and keep `moq-lite-07` wire-identical backed by `kixel_net::route` (rejected: skipping `moq-lite-08` and leaving routing baked into the latest `moq-lite` draft). (The earlier "mark for deletion on the next bump after `0.23`" clause is superseded below.)

Decided 2026-12-24 (maintainer, `/quest-plan` clean-room architecture):
- ✅ Published wire versions are never dropped (`AGENTS.md`); keep the `moq-lite-07` routing bridge permanently instead of marking it as a temporary shim for deletion after `0.23` (superseding the 2026-12-06 deletion mark).

Decided 2026-12-21 (maintainer, `/quest-plan` for [#12656](https://github.com/moq-dev/moq/issues/12656), with Neon advice):
- ✅ Keep `moq-lite-08-wip` and the `[kixel]` default-on flip in `0.23` so default `0.22.x` relays stay on `moq-lite-07` until `kixel-00-wip` freezes and `@kixel/net` JS interop lands (preventing `0.22.x` <-> `0.23` rollout mismatches on evolving `-wip` framing). Keep `kixel-00-wip` out of `moq_net::Version` (`rs/moq-net/src/version.rs` holds MoQ versions including `moq-lite-08-wip` only).

Decided 2026-12-24 (maintainer, on [#12405](https://github.com/moq-dev/moq/pull/12405)):
- ✅ Timing-only metadata is a firm part of `moq-lite-08-wip`, including the transcoder timing from [#12416](https://github.com/moq-dev/moq/pull/12416) (rejected: leaving it conditional, which drops [lazy HLS demand](/quest/0.23.x/hls-lazy-demand.md)).
- ✅ One metadata API without frame sizes (rejected: an optional size; a second `timestamps` API).
- ✅ A transcoded rendition's timing may repeat its source's frame times (on [#13606](https://github.com/moq-dev/moq/pull/13606); replaces the 2026-12-22 ruling on [#12416](https://github.com/moq-dev/moq/pull/12416) that they must match its own output one to one).

Steps:
- Add opt-in `moq-lite-08-wip` in `drafts/draft-lcurley-moq-lite.md`, `rs/moq-net`, and `js/net` with relay routing messages (`ROUTE`, `ROUTE_END`, `DEAD`, `DRAIN`, `ANNOUNCE_FLOOR`, `Marked`, `Chain`, or `Node` fields) stripped out: edge discovery and pub/sub only (custom non-Kixel routers can attach via [pluggable-routing](/quest/0.23.x/pluggable-routing.md) once that lands; `#12414` and `#12742` were reverted from `0.22.x` in [moq-dev/moq#13279](https://github.com/moq-dev/moq/pull/13279)).
- **1-RTT connection auth (`AUTH_GRANT`, folded from `lite-answer-before-auth-verdict`, decided 2026-12-18 & 2026-12-28)**: on `moq-lite-08-wip`, name the auth verdict `AUTH_GRANT` (replacing `AUTH_OK`) and allow either endpoint to send an unsolicited connection-credential `AUTH_GRANT` (or `AUTH_ERROR` + FIN) on bidi stream `0x7` at session start without waiting for an empty `AUTH` request, keeping `0x7` non-empty `AUTH(token)` presentation/withdrawal intact and leaving `moq-lite-07` unchanged (2 RTT). Update `startup_rtts.rs` to verify 1-RTT discovery on `moq-lite-08-wip`, update the auth sections of `drafts/draft-lcurley-moq-lite.md`, and update `AUTH_OK` references in `quest/0.24/regrant-route-recheck.md` and `quest/parked/peer-grant-bound.md`.
- Restore timing-only metadata on `moq-lite-08-wip`, from [#12414](https://github.com/moq-dev/moq/pull/12414) (reverted in [#13279](https://github.com/moq-dev/moq/pull/13279)): a metadata `FRAME` carries its timestamp and no size, and `GROUP_END` may come before any frame. Kixel links carry lite-07's framing today (`lite::Version::Kixel`), so change them too, or a relay hop still wakes a lazy encoder.
- Remove frame sizes from the one metadata API in every language, readers and writers alike: `meta::Group::next_header`, `append_header`, `create_header` and `write_header` in `moq-net`, their `@moq/net` mirrors, and `FrameHeader` in `moq-ffi` and its wrappers. Only `moq-hls` decides anything by them, to guess at pause markers, and [part windows](/quest/0.23/hls-part-windows.md) end that. `moq-archive` keeps sizes in its stored frame tables, for ranged payload reads. Lite-07 still sends exact sizes, so a relay answers a lite-07 metadata subscription from payload. `libmoq` does the same to fill `moq_header.size`, since its C structs are frozen until [it retires](/quest/parked/c-retire.md).
- Serve timing from `moq-transcode`, from [#12416](https://github.com/moq-dev/moq/pull/12416): a rung's metadata repeats its source's group starts, frame times and ends, and neither starts the encoder nor extends its linger. The draft says a metadata frame is not the frame; add that its times only say how far the group has got. Where the upstream carries timing-only metadata, a relay must not answer timing from a payload copy, whose times may differ from the source's; the draft's Metadata section allows that today. Older upstreams keep the payload fallback. Drop #12416's `metadata::mirror`, which [#13408](https://github.com/moq-dev/moq/pull/13408) made unnecessary.
- Resume payload from metadata by time, never by frame index, since a rung may encode fewer frames than its source. Change the contracts that promise matching frames: `meta.rs`'s `skip_to` advice, `serve_meta`, their `js/net` mirrors, and the draft's Metadata section.
- Make standby failover compare by time too (`standby.rs`, `rival.rs`, and their `js/net` mirrors):
  - A copy owes a reported frame only while its newest time is behind it.
  - Only payload counts as the serving identity's progress. A rival replaces it once every route of that identity has been silent for the budget, even if its timing advances, or a hung encoder would never fail over.
  - Until a track delivers its first frame, double the budget after each move, so an encoder slower to start than the 2 second default isn't moved forever.
  - Test a cold rung, a hung encoder, and a 30 fps rung of a 60 fps source.
- Bridge `moq-lite-08-wip` edge sessions into `kixel_net::route::Node` alongside `kixel-00-wip`, `moq-lite-07`, and `moq-transport` in `rs/moq-net`, keeping the `moq-lite-07` routing bridge permanently per `AGENTS.md`'s no-drop published wire version rule.
- Clean up the `0.22.x` additive `kixel-net` routing workaround now that `phase = "breaking"` is open: mark `kixel_net::route::node::Attr` `#[non_exhaustive]` and decide whether [`kixel_net::link`](/rs/kixel-net/src/link/mod.rs) keeps one `route::Node` per service or folds them into one service-keyed `Node`.
- Flip `rs/moq-relay`'s `[kixel]` default to enabled (cluster peer dials offering `kixel-00-wip` first with `moq-lite-07` fallback; edge listeners accepting `kixel-00-wip`, `moq-lite-08-wip`, `moq-lite-07`, and `moq-transport` on the same port). Graduate any `_kixel`-gated `moq-tokio` transport-boundary Kixel hooks to their final `0.23` public API if external embedders need them.
- Once `[kixel]` defaults to on so default `fault_schedules` (`rs/moq-relay/tests/integration/fault_schedules/world.rs:429-433`) runs `kixel-00-wip`, delete the `#13406` `KNOWN` entry (`"a routing loop across three relays ends with its routes"` at `rs/moq-relay/tests/integration/fault_schedules.rs:106-109`, merged in [moq-dev/moq#13416](https://github.com/moq-dev/moq/pull/13416)) and the `Tables::ringed` carve-out (`rs/moq-relay/tests/integration/fault_schedules.rs:169-174` and `rs/moq-relay/tests/integration/fault_schedules/world.rs:92-136`), and verify `MOQ_FAULT_SEED=1 MOQ_FAULT_CASE=1365 MOQ_FAULT_CASES=1 just test fault-schedules` passes under default config.
- Verify mixed `0.22` (`moq-lite-07`) <-> `0.23` (`kixel-00-wip` falling back to `moq-lite-07`) relay clusters with multi-hop failover, `moq-lite-08-wip` edge clients, gossip-free regional/manual custom routing over `moq-lite-08-wip`, and Rust<->JS interop. Run `just check`, `just drafts check`, and `just test interop --all`.

Public API: `moq-relay` `[kixel]` default flipped to enabled (`kixel-00-wip` first with `moq-lite-07` fallback), `moq-net` / `@moq/net` `moq-lite-08-wip` version support, metadata without frame sizes in every language (breaking), `#[non_exhaustive]` `kixel_net::route::node::Attr` + consolidated multi-service `route::Node`, and graduated `moq-tokio` Kixel transport hooks if exposed. Wire: new `moq-lite-08-wip` draft, metadata frames without sizes on it and `kixel-00-wip`, and default cluster ALPN promotion to `kixel-00-wip`.

## Required

- [List HLS parts as fixed time windows](/quest/0.23/hls-part-windows.md) - ends the last use of metadata frame sizes
- [Implement @kixel/net and @moq/net over kixel-00-wip in JS](/quest/0.23/kixel-net/js-kixel-net.md) - ensures Rust and JS `@moq/net` / `@kixel/net` interop before promoting defaults

## Closes

- [#13046](https://github.com/moq-dev/moq/issues/13046)
- [#13406](https://github.com/moq-dev/moq/issues/13406)

## Related

- [Start a lazy HLS encoder only when a player fetches media](/quest/0.23.x/hls-lazy-demand.md) - builds on the timing-only metadata
