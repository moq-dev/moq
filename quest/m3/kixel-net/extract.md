# [L] Extract kixel-net foundation and sans-IO router from moq-net

## Goal

A new public `rs/kixel-net` crate in the `moq-dev/moq` workspace owns the media-agnostic networking primitives (`Path`, `Prefix`, `Prefixes`, `Identity`, `NodeId`, `transport::poll` traits, `auth` grants/permits, `goaway`, `probe`) and the sans-IO path-vector router (`route::Router`, `route::Node`, `route::prefix`, `route::reader`), with zero dependency on `moq-net`. `moq-net` depends on `kixel-net`, re-exports shared types (`Path`, `Identity`, `Prefixes`, `transport`, `auth`, `goaway`) to minimize downstream churn, and drives its unchanged `moq-lite-07` wire through `kixel_net::route` as a library.

## Plan

Decided 2026-12-06 (maintainer, `/quest-plan`): ✅ start `rs/kixel-net` inside the `moq-dev/moq` workspace (extracting to a standalone repo later once the API stabilizes) with `moq-net` depending on `kixel-net` (never the reverse) and one crate holding both the sans-IO router (`default = []`) and async link layer (`async` feature) (rejected: creating `kixel-ai/kixel-net` immediately; splitting `kixel-route` and `kixel-link` into separate crates upfront; making `kixel-net` depend on `moq-net`).

Amended 2026-12-07 (maintainer, `/quest-plan`): ✅ supersede the one-crate async link layer choice above: keep `rs/kixel-net` strictly sans-IO foundation primitives and `route/` below `moq-net` (matching [moq-dev/moq#11083](https://github.com/moq-dev/moq/pull/11083)), and assign the async `kixel-00-wip` link driver and wire codec to a sibling crate (`rs/kixel-wire`, beside `rs/moq-wire`) in [wire.md](/quest/m3/kixel-net/wire.md) so wire edits never trigger a 41-crate rebuild cascade through `moq-net`.

This quest makes no wire changes, so it can land during `phase = "api"` (after the `0.22.0` cut) ahead of the `kixel-00-wip` wire quests.

Steps:
- Create `rs/kixel-net` (MIT OR Apache-2.0, strictly sans-IO foundation primitives and `route/` with `default = []`, `fuzz`/`test-support` features, and no async link driver or `kixel-00-wip` codec; those live in sibling `rs/kixel-wire`).
- Move `Path`/`Prefix`/`Prefixes`, `Identity`, `NodeId`, `transport` (poll traits and `memory` transport), `auth` (grants/permits), `goaway`, `probe`, `clock`, and `route/` (`mod.rs`, `relay.rs`, `node.rs`, `prefix.rs`, `reader.rs`, tests, and route benches/verification hooks) from `rs/moq-net` into `rs/kixel-net`.
- Keep `kixel-net` strictly media-agnostic: no broadcasts, tracks, groups, frames, caches, or IETF MoQ types. Keep `route::Item` generic so `moq-net` and future services attach their own claim attributes.
- Update `rs/moq-net`, `rs/moq-tokio`, `rs/moq-uring`, `rs/moq-relay`, and workspace dependents to import or re-export the shared primitives from `kixel-net`. Verify `moq-lite-07` wire behavior and all existing route, fuzz, and interop tests pass unchanged.
- Regenerate `nix/Cargo.nix` and `workspace-hack` as needed (`just fix`), and run `just check`.

Public API: introduces public crate `kixel-net`; `moq-net` re-exports moved types (`Path`, `Identity`, `Prefixes`, `transport`, `auth`, `goaway`) with breaking path/trait-origin adjustments where needed for `0.23`. Wire: none (`moq-lite-07` stays byte-for-byte identical).

## Required

- [Release cut](/quest/m3/release/cut.md) - `0.22.0` ships before this breaking crate split starts

## Related

- [Cluster routing](/quest/m3/cluster-routing/README.md) - route-layer invariants preserved across the extraction
- [Move wire protocols into moq-wire](/quest/m3/moq-wire-crate.md) - reconciled 3-crate stack (`kixel-net` -> `moq-net` -> `moq-wire`) ordered after this split
- [Route wakes](/quest/m3/route-wakes.md) - routing wake work affected by the `route/` move
- [Announce state cost](/quest/m3/announce-state-cost.md) - route-layer bounds affected by the `route/` move
