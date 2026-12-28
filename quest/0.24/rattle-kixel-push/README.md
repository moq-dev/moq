# [XS] Port kixel-00-wip link control and Service::MoqPush to native Rattle

## Goal

Graduate the `kixel_route`, `kixel_relay`, and `kixel_node` Rattle crates into `moq-dev/moq`, and implement modular `#![never_panics]`, `#![total]`, memory-bounded sans-IO `kixel-00-wip` link control (`SETUP`, `AUTH`, `ROUTE`, and `GOAWAY`, excluding `PROBE` `0x4`) and `Service::MoqPush` (`0x30`/`0x32` codecs, `Counted` group accounting, and publisher/listener state machines) Rattle crates directly in `moq-dev/moq`'s `rattle/` directory, all proven in 64-bit Rattle MIR with bidirectional `rs/kixel-net` and `rs/moq-net` interop and `klaw` verification. Once all five child quests land, verify the combined proof, MIR-upload, interop, and trust-boundary documentation state, file the follow-up runtime binding cutover issue if not yet filed, and delete this epic to close [#14679](https://github.com/moq-dev/moq/issues/14679).

Non-goals:
- Cutting `rs/kixel-net`, `rs/moq-net`, `js/kixel-net`, `js/net`, or native Rattle servers over via `mir2rs`, `snek js`, or native bindings here (Scope #3 of [#14679](https://github.com/moq-dev/moq/issues/14679) is deliberately deferred to follow-up issues after `kixel-ai/rattle2`'s `mir2llvm` wasm32 backend spike [`quest/m14/mir2llvm-wasm32-spike.md`](https://github.com/kixel-ai/rattle2/blob/main/quest/m14/mir2llvm-wasm32-spike.md) and measured perf/parity checks settle, matching [rattle-sansio-sessions/README.md](/quest/0.24/rattle-sansio-sessions/README.md)).
- Implementing `PROBE` (`0x4`) bandwidth probing in the initial `kixel-00-wip` link control scope (reset incoming `0x4` streams with `NOT_SUPPORTED`; `PROBE` can be added as a separate follow-up once needed).
- Porting `Service::Stream` (`0x10`), `Service::Datagram` (`0x11`), or `Service::Moq` (`0x20..=0x2f`) drivers in this epic (the link driver dispatches configured service stream ranges, while this epic implements `Service::MoqPush` `0x30..=0x3f` only).
- Adding shadow ports inside `kixel-ai/rattle2` (moved from [kixel-ai/rattle2#594](https://github.com/kixel-ai/rattle2/issues/594) under the 2026-12-27 shadow-port freeze).
- Changing any public Rust/JS/FFI API or wire format (`Public API: none. Wire: none.`).

## Plan

Decided 2026-12-27 (maintainer, [#14679](https://github.com/moq-dev/moq/issues/14679)):
- ✅ Plan a sans-IO-only `[XL]` epic in `quest/0.24/rattle-kixel-push/` (five independently landable `[M]` child quests plus this `[XS]` closing `README.md`) mirroring [rattle-sansio-sessions/README.md](/quest/0.24/rattle-sansio-sessions/README.md), dropping Scope #3 bindings cutover (`mir2rs`, `snek js`, and native Rattle server bindings deferred to follow-up issues after `mir2llvm` wasm32 and perf parity settle), adding `kixel_route`/`kixel_relay`/`kixel_node` graduation, and excluding `PROBE` (`0x4`) from the initial link control scope (rejected: closing as unready until `0.23` stabilizes `kixel-00-wip` and [#13783](https://github.com/moq-dev/moq/issues/13783) lands; parking in `quest/parked/rattle-kixel-push/`; including Scope #3 bindings cutover now).

Standing rules across all child quests:
- **Modular single-owner crates:** Keep new and modified sans-IO Rattle crates small (`<= ~1,000` LOC where practical), single-owner (`&mut self` + events), `#![never_panics]`, and `#![total]`, bounding every peer-controlled map, queue, and buffer by spent credit or an explicit documented limit well above real use.
- **Layering discipline:** Preserve the `0.23` layering boundary (`rs/kixel-net` owns `kixel-00-wip` link control, `Metadata`, and `route::Node`; `rs/moq-net` depends on `kixel-net` and owns `Service::MoqPush` with zero pull `Origin` / `ANNOUNCE` / `SUBSCRIBE` coupling). Never introduce a dependency from `rattle/kixel_*` crates onto `rattle/moq_*` crates.
- **Match `main` at implementation time:** `kixel-00-wip` is an unpublished `-wip` wire protocol whose `0.23` quests ([lite-08-and-defaults.md](/quest/0.23/kixel-net/lite-08-and-defaults.md), [js-kixel-push.md](/quest/0.23/kixel-net/js-kixel-push.md), and [moq-publish.md](/quest/0.23/moq-publish.md)) may adjust timing-only metadata framing on `Version::Kixel` Group Streams or `kixel_net::route::Node` / `Attr` structure before `0.24` executes. Each child verifies `rs/kixel-net`, `rs/moq-net`, and `drafts/draft-lcurley-kixel.md` on `main` when starting.
- **Trust boundary:** Rattle proves 64-bit MIR (`core`/`alloc`) only. `mir2rs`, any web/Wasm backend (`snek js`), `rustc`, `klaw` model checks, ASan/Miri, and bidirectional `rs/kixel-net` + `rs/moq-net` interop remain tested only. Every child updates its crate's proven-vs-tested documentation accordingly.
- **Proving and MIR uploads:** Run `snek prove --check` on Linux (`x86_64` or `aarch64`) with bwrap-free standalone `snek`, upload updated MIR objects to `https://mir.moq.dev` via `snek upload` (`SNEK_R2_*` from `bws`), and verify `snek upload --check` and `just ci`.

Execution structure:
- **Parallel foundations (both gated on `moq-auth-rattle` via this epic):**
  1. [Graduate kixel_route, kixel_relay, and kixel_node Rattle crates into moq](/quest/0.24/rattle-kixel-push/graduate-kixel-route.md) (`[M]`, also waiting on upstream `kixel-ai/rattle2` Wave 1 / route crate availability)
  2. [Implement kixel-00-wip link control and Metadata codecs in Rattle](/quest/0.24/rattle-kixel-push/kixel-link-wire.md) (`[M]`, no upstream Wave 1 wait)
- **Parallel link driver and push wire codecs:**
  3. [Implement sans-IO kixel-00-wip link control driver in Rattle](/quest/0.24/rattle-kixel-push/kixel-link-driver.md) (`[M]`, requires `graduate-kixel-route.md` and `kixel-link-wire.md`)
  4. [Implement Service::MoqPush wire codecs and bounded Counted group accounting in Rattle](/quest/0.24/rattle-kixel-push/moq-push-wire.md) (`[M]`, requires `kixel-link-wire.md`; runs in parallel with `graduate-kixel-route.md` and `kixel-link-driver.md`)
- **Push session state machines:**
  5. [Implement sans-IO Service::MoqPush publisher and listener state machines in Rattle](/quest/0.24/rattle-kixel-push/moq-push-session.md) (`[M]`, requires `kixel-link-driver.md`, `moq-push-wire.md`, and [graduate-base-cores.md](/quest/0.24/rattle-sansio-sessions/graduate-base-cores.md))

### Closing task (this epic `README.md`, after all five children merge)

1. Run `snek prove --check`, `snek upload --check`, `just ci`, and bidirectional `rs/kixel-net` + `rs/moq-net` interop tests across the graduated `rattle/kixel_{route,relay,node}` crates and new `rattle/kixel_link_*` and `rattle/moq_push_*` crates on Linux (`x86_64` or `aarch64`).
2. Confirm proven-vs-tested trust-boundary docs for every crate in this suite distinguish 64-bit MIR proofs from tested translation/simulation/interop layers, and confirm no public API or wire change was introduced (`just api-diff`).
3. File a follow-up GitHub issue tracking the Scope #3 binding cutover (`mir2rs` into `rs/kixel-net` / `rs/moq-net`, `snek js` into `@kixel/net` / `@moq/net`, and native Rattle server bindings, gated on `mir2llvm` wasm32 and measured perf/parity) if none exists yet, and delete this epic `README.md` to close [#14679](https://github.com/moq-dev/moq/issues/14679).

Public API: none. Wire: none.

## Required

- [Graduate moq_auth from rattle2 as native Rattle](/quest/0.24/moq-auth-rattle/README.md) - establishes the standalone `snek` toolchain, foundation crates (`kio`, `paths`, `kixel_net`), and native Rattle workflow in `moq-dev/moq` ([#13783](https://github.com/moq-dev/moq/issues/13783))

## Closes

- [#14679](https://github.com/moq-dev/moq/issues/14679)

## Related

- [Complete sans-IO moq-lite and moq-transport Rattle session state machines](/quest/0.24/rattle-sansio-sessions/README.md) - sibling sans-IO Rattle epic ([#14627](https://github.com/moq-dev/moq/issues/14627)) whose [graduate-base-cores.md](/quest/0.24/rattle-sansio-sessions/graduate-base-cores.md) supplies `rattle/moq_track` for `moq-push-session.md`
- [Prepare standalone snek toolchain and Rattle foundation crates](/quest/0.23.x/moq-auth-rattle/README.md) - `snek` toolchain and foundation crate (`kio`, `paths`, `kixel_net`) prerequisites ([#14480](https://github.com/moq-dev/moq/issues/14480))
- [Split mesh routing into kixel-net with MoQ as its multicast service](/quest/0.23/kixel-net/README.md) - `0.23` `kixel-00-wip` link and `@kixel/net` stabilization track
- [Add moq-lite-08-wip and enable kixel-00-wip by default](/quest/0.23/kixel-net/lite-08-and-defaults.md) - `0.23` `kixel-00-wip` timing-only metadata framing and `route::Node` / `Attr` evolution
- [Add N:1 anycast MoQ PUBLISH to moq-lite-08-wip and IETF moq-transport](/quest/0.23/moq-publish.md) - `0.23` N:1 anycast push specification and cross-wire semantics
- [Port kixel-00-wip link control and Service::MoqPush (PUBLISH) to native Rattle](https://github.com/kixel-ai/rattle2/issues/594) - retired upstream `rattle2` issue moved to [#14679](https://github.com/moq-dev/moq/issues/14679)
- [moq-dev/metrics companion issue](https://github.com/moq-dev/moq/issues/14674) - downstream Rattle-first telemetry consumer motivating `Service::MoqPush`

## Hosts

- linux - proving Rattle/AnTT contracts and checking MIR with bwrap-free `snek` runs on Linux (`x86_64` or `aarch64`)
- x86_64
- aarch64
