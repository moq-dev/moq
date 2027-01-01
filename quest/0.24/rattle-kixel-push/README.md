# [XS] Port kixel-00-wip link control and Service::MoqPush to native Rattle

## Goal

Implement modular `#![never_panics]`, `#![total]`, memory-bounded sans-IO `kixel-00-wip` link control (`SETUP`, `AUTH`, `ROUTE`, `GOAWAY`, and `PROBE` `0x4`) and `Service::MoqPush` (`0x30`/`0x32` codecs, `Counted` group accounting, and publisher/listener state machines) Rattle crates directly in `moq-dev/moq`'s `rattle/` directory (building on `rattle/kixel_{route,relay,node}` and `rattle/live_track` graduated in `0.23` by [moq-net-redesign](/quest/0.23/moq-net-redesign/README.md)), cut `rs/kixel-net`, `rs/moq-net`, `@kixel/net`, and `@moq/net` over to them (retiring the remaining hand-written Rust/TS `kixel-00` link and `Service::MoqPush` implementations), all proven in 64-bit Rattle MIR with bidirectional interop and `klaw` verification. Once all six child quests land, verify the combined proof, MIR-upload, interop, and trust-boundary documentation state, and delete this epic to close [#14679](https://github.com/moq-dev/moq/issues/14679).

Non-goals:

- Adding shadow ports inside `kixel-ai/rattle2` (moved from [kixel-ai/rattle2#594](https://github.com/kixel-ai/rattle2/issues/594) under the 2026-12-27 shadow-port freeze).
- Changing any public Rust/JS/FFI API or wire format (`Public API: none. Wire: none.`).

## Plan

Decided 2026-12-27 (maintainer, [#14679](https://github.com/moq-dev/moq/issues/14679), updated 2026-12-28): originally planned as a sans-IO-only epic deferring Scope #3 runtime cutovers.

Updated 2027-01-01 (maintainer, `/quest-plan` full off-Rust Rattle/snek roadmap): ✅ overturn the Scope #3 cutover deferral and add [cutover-rs-and-js.md](/quest/0.24/rattle-kixel-push/cutover-rs-and-js.md) (`[M]`) to cut `rs/kixel-net` (`src/link/*` including `Service::Stream` `0x10` / `Service::Datagram` `0x11`), `rs/moq-net` (`src/link/push/*`), `@kixel/net`, and `@moq/net` over to the Rattle crates via `snek`/`mir2rs` and `snek js` (`mir2llvm` `wasm32`) and delete the remaining hand-written Rust/TS `kixel-00` link and push code (rejected: leaving `rs/kixel-net` and `rs/moq-net`'s `link/push` in Rust after building the Rattle cores).

Standing rules across all child quests:

- **Modular single-owner crates:** Keep new and modified sans-IO Rattle crates small (`<= ~1,000` LOC where practical), single-owner (`&mut self` + events), `#![never_panics]`, and `#![total]`, bounding every peer-controlled map, queue, and buffer by spent credit or an explicit documented limit well above real use.
- **Layering discipline:** Preserve the `0.23` layering boundary (`rs/kixel-net` owns `kixel-00-wip` link control, `Metadata`, and `route::Node`; `rs/moq-net` depends on `kixel-net` and owns `Service::MoqPush` with zero pull `Origin` / `ANNOUNCE` / `SUBSCRIBE` coupling). Never introduce a dependency from `rattle/kixel_*` crates onto `rattle/moq_*` crates.
- **Match `main` at implementation time:** `kixel-00-wip` is an unpublished `-wip` wire protocol whose `0.23` quests ([timing-only-metadata.md](/quest/0.23/kixel-net/timing-only-metadata.md), [lite-08-and-defaults.md](/quest/0.23/kixel-net/lite-08-and-defaults.md), [js-kixel-push.md](/quest/0.23/kixel-net/js-kixel-push.md), and [moq-publish.md](/quest/0.23/moq-publish.md)) may adjust timing-only metadata framing on `Version::Kixel` Group Streams before `0.24` executes. Each child verifies `rs/kixel-net`, `rs/moq-net`, and `drafts/draft-lcurley-kixel.md` on `main` when starting.
- **Trust boundary:** Rattle proves 64-bit MIR (`core`/`alloc`) only. `mir2rs`, any web/Wasm backend (`snek js`), `rustc`, `klaw` model checks, ASan/Miri, and bidirectional `rs/kixel-net` + `rs/moq-net` interop remain tested only. Every child updates its crate's proven-vs-tested documentation accordingly.
- **Proving and MIR uploads:** Run `snek prove --check` on Linux (`x86_64` or `aarch64`) with bwrap-free standalone `snek`, upload updated MIR objects to `https://mir.moq.dev` via `snek upload` (`SNEK_R2_*` from `bws`), and verify `snek upload --check` and `just ci`.

Execution structure ([`rattle/`](/rattle/README.md) already has `snek-v0.2.0`, `kio`, `paths`, `kixel_net`, `kixel_{route,relay,node}`, and `live_track` on `main`, so this epic no longer waits on [moq-auth-rattle](/quest/0.24/moq-auth-rattle/README.md)):

- **Link codecs:**
  1. [Implement kixel-00-wip link control and Metadata codecs in Rattle](/quest/0.24/rattle-kixel-push/kixel-link-wire.md) (`[M]`)
- **Parallel link driver and push wire codecs:**
  2. [Implement sans-IO kixel-00-wip link control driver in Rattle](/quest/0.24/rattle-kixel-push/kixel-link-driver.md) (`[M]`, requires `kixel-link-wire.md`)
  3. [Implement Service::MoqPush wire codecs and bounded Counted group accounting in Rattle](/quest/0.24/rattle-kixel-push/moq-push-wire.md) (`[M]`, requires `kixel-link-wire.md`; runs in parallel with `kixel-link-driver.md`)
- **Push session state machines & `PROBE` (`0x4`):**
  4. [Implement sans-IO Service::MoqPush publisher and listener state machines in Rattle](/quest/0.24/rattle-kixel-push/moq-push-session.md) (`[M]`, requires `kixel-link-driver.md` and `moq-push-wire.md`)
  5. [Port kixel-00-wip PROBE (0x4) bandwidth probing to native Rattle](/quest/0.24/rattle-kixel-push/kixel-link-probe.md) (`[S]`, requires `kixel-link-driver.md`; preserves shipped `link.probe()` / `recv_bandwidth` before cutover)
- **Runtime cutover & Rust/TS deletion:**
  6. [Cut rs/kixel-net, rs/moq-net, and JS over to Rattle kixel link and Service::MoqPush](/quest/0.24/rattle-kixel-push/cutover-rs-and-js.md) (`[M]`, requires `kixel-link-driver.md`, `kixel-link-probe.md`, and `moq-push-session.md`)

### Closing task (this epic `README.md`, after all six children merge)

1. Run `snek prove --check`, `snek upload --check`, `snek rs verify-package`, `just ci`, and full Rust/JS interop tests across the graduated `rattle/kixel_{route,relay,node}` crates and new `rattle/kixel_link_*` and `rattle/moq_push_*` crates on Linux (`x86_64` or `aarch64`).
2. Confirm proven-vs-tested trust-boundary docs for every crate in this suite distinguish 64-bit MIR proofs from tested translation/simulation/interop layers, confirm hand-written `kixel-00` link and `Service::MoqPush` Rust/TS protocol code is deleted, and delete this epic `README.md` to close [#14679](https://github.com/moq-dev/moq/issues/14679).

Public API: none. Wire: none.

## Closes

- [#14679](https://github.com/moq-dev/moq/issues/14679)

## Related

- [Graduate moq_auth from rattle2 as native Rattle](/quest/0.24/moq-auth-rattle/README.md) - sibling `0.24` Rattle graduation epic (standalone `snek-v0.2.0` and foundation crates `rattle/{kio,paths,kixel_net}` are already on `main`, so `rattle-kixel-push` runs in parallel)
- [Split mesh routing into kixel-net with MoQ as its multicast service](/quest/0.23/kixel-net/README.md) - `0.23` `kixel-00-wip` link and `@kixel/net` stabilization track
- [Enable kixel-00-wip by default in moq-relay and run mixed-cluster acceptance](/quest/0.23/kixel-net/lite-08-and-defaults.md) - `0.23` `kixel-00-wip` default promotion
- [Remove metadata frame sizes and serve timing-only metadata from moq-transcode](/quest/0.23/kixel-net/timing-only-metadata.md) - `0.23` `kixel-00-wip` timing-only metadata framing
- [Add N:1 anycast MoQ PUBLISH to moq-lite-08-wip and unified Rust/JS session APIs](/quest/0.23/moq-publish.md) - `0.23` N:1 anycast push specification and cross-wire semantics
- [Port kixel-00-wip link control and Service::MoqPush (PUBLISH) to native Rattle](https://github.com/kixel-ai/rattle2/issues/594) - retired upstream `rattle2` issue moved to [#14679](https://github.com/moq-dev/moq/issues/14679)
- [moq-dev/metrics companion issue](https://github.com/moq-dev/moq/issues/14674) - downstream Rattle-first telemetry consumer motivating `Service::MoqPush`

## Hosts

- linux - proving Rattle/AnTT contracts and checking MIR with bwrap-free `snek` runs on Linux (`x86_64` or `aarch64`)
- x86_64
- aarch64
