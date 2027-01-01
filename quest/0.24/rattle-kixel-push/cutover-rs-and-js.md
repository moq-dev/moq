# [M] Cut rs/kixel-net, rs/moq-net, and JS over to Rattle kixel link and Service::MoqPush

## Goal

Cut `rs/kixel-net` (`src/link/*`, including `Service::Stream` `0x10` and `Service::Datagram` `0x11` dispatch), `rs/moq-net` (`src/link/push/*`), `@kixel/net` (`js/kixel-net`), and `@moq/net` (`js/net` push) over to the proven native Rattle `kixel_link_*` and `moq_push_*` crates via `snek`/`mir2rs` (`snek rs materialize` / `snek rs verify-package`) and `snek js` (`mir2llvm` `wasm32`), deleting the remaining hand-written Rust and TypeScript `kixel-00` link and `Service::MoqPush` protocol state machines with zero public API or wire regressions.

Non-goals: breaking public `kixel-net`/`moq-net`/`@kixel/net`/`@moq/net` APIs or `kixel-00` wire framing (including `PROBE` `0x4` bandwidth probing, ported ahead of cutover by [kixel-link-probe.md](/quest/0.24/rattle-kixel-push/kixel-link-probe.md)); replacing Tokio/WebTransport transport I/O loops here.

## Plan

Decided 2027-01-01 (maintainer, `/quest-plan` full off-Rust Rattle/snek roadmap): ✅ overturn the 2026-12-27 Scope #3 deferral and cut Rust and JS directly over to the proven Rattle `kixel_link_*` and `moq_push_*` crates so zero hand-written `kixel-00` link or push protocol logic stays in Rust or TypeScript (rejected: building sans-IO Rattle crates while leaving `rs/kixel-net` and `rs/moq-net`'s `link/push` in Rust).

### Steps

1. **Extend Rattle link dispatch for `Service::Stream` (`0x10`) and `Service::Datagram` (`0x11`)** if any thin framing/dispatch pieces remain outside `kixel-link-driver.md`, proving bounds and non-panicking behavior in 64-bit Rattle MIR and uploading MIR via `snek upload`.
2. **Rust cutover (`rs/kixel-net` and `rs/moq-net`):**
   - Route `rs/kixel-net/src/link/*` through the `mir2rs`-emitted `kixel_link_*` core and `rs/moq-net/src/link/push/*` through `moq_push_*` (using the std-only zero-`build-dep` `build.rs` + `snek rs materialize` / `snek rs verify-package` pipeline from [cutover-rs.md](/quest/0.23/moq-net-redesign/cutover-rs.md) and [kixel-net-rattle-cutover.md](/quest/0.23.x/kixel-net-rattle-cutover.md)).
   - Delete superseded hand-written Rust link control, `heard.rs`, and `link/push/{driver,egress,ingress,handoff,streams,switch,account}.rs` state machines.
3. **JS cutover (`js/kixel-net` and `js/net`):**
   - Route `@kixel/net` and `@moq/net` push through `snek js` (`mir2llvm` `wasm32`) and delete the duplicated hand-written TypeScript `kixel-00` link and push state machines.
4. **Trust boundary & verification:**
   - Document proven (64-bit MIR) vs tested (`mir2rs`, `snek js`, transport adapters, interop) boundaries in `rs/kixel-net/README.md`, `rs/moq-net/README.md`, and `js/kixel-net/README.md`.
   - Run `snek prove --check`, `snek upload --check`, `snek rs verify-package`, `just test interop --all`, `rs/moq-net/tests/integration/push`, `just api-diff --deny`, and `just ci`.

Public API: none. Wire: none.

## Role

- advice - cross-language Rattle `mir2rs` and `snek js` protocol cutover

## Required

- [Implement sans-IO kixel-00-wip link control driver in Rattle](/quest/0.24/rattle-kixel-push/kixel-link-driver.md) - provides the proven link control driver
- [Port kixel-00-wip PROBE (0x4) bandwidth probing to native Rattle](/quest/0.24/rattle-kixel-push/kixel-link-probe.md) - preserves shipped `PROBE` (`0x4`) / `recv_bandwidth` before deleting hand-written `link/probe.rs` and `js/kixel-net` probing
- [Implement sans-IO Service::MoqPush publisher and listener state machines in Rattle](/quest/0.24/rattle-kixel-push/moq-push-session.md) - provides the proven push publisher and listener state machines

## Related

- [Cut rs/kixel-net route engine over to native Rattle (kixel_relay/kixel_node) and delete legacy Rust port](/quest/0.23.x/kixel-net-rattle-cutover.md) - cuts `rs/kixel-net`'s routing half over first
- [Cut @moq/net (js/net) over to Rattle wasm32 or thin edge client and delete legacy TS mirror](/quest/0.23/moq-net-redesign/cutover-js.md) - establishes the `snek js` `wasm32` packaging pattern

## Hosts

- linux - `snek prove --check`, MIR upload check, and `snek rs verify-package` run on Linux (`x86_64` or `aarch64`)
- x86_64
- aarch64
