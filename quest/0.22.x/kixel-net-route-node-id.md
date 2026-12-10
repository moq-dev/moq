# [S] Type kixel-net NodeName.relay and router Id as NodeId

## Goal

Retype `kixel_net::route::Id` and `NodeName.relay` from bare `u64` to `kixel_net::NodeId` (`NonZeroU64`), enforce non-zero decoding at `moq-net`'s wire boundary, and update router tests and Agda route-algebra vectors before `kixel-net 0.1.0` first publishes.

Non-goals: changing `moq-net`'s public API or wire format (relay ID `0` is already invalid on the wire).

## Plan

Decided 2026-12-09 (maintainer, `/quest-import` of [moq-dev/moq#11174](https://github.com/moq-dev/moq/issues/11174)): ✅ land this type-level cleanup in `0.22.x` while `kixel-net` is unpublished (`0.1.0`, exempt in `version.json`) so its first publish ships with `NodeId` instead of needing an immediate `0.2` break (rejected: `0.24`; closing).

- Replace `pub type Id = u64` (`rs/kixel-net/src/route/mod.rs:81`) with `NodeId` (or use `NodeId` directly on `NodeName.relay` in `rs/kixel-net/src/route/relay.rs:106-119` and across `kixel-net::route`).
- Remove the `debug_assert!(me.relay != 0)` in `Node::new` (`rs/kixel-net/src/route/node.rs:432-433`), stop throwing away `NonZeroU64` in `Node::origin` (`node.rs:484-486`), and make `rs/moq-net/src/route.rs:24-26` (`hop(relay)`) infallible by enforcing non-zero `NodeId` at wire decode.
- **Agda vector trap:** `rs/kixel-net/src/route/tests/algebra.rs:29` currently defines `const ME: NodeName = NodeName { relay: 0, marked: false };`, and `Vectors.agda` + `ClaimVectors.agda` (under `rs/moq-net/verify/route-algebra/` or `rs/kixel-net/verify/route-algebra/` once [kixel-net-extraction-cleanups](/quest/0.22.x/kixel-net-extraction-cleanups.md) moves them) encode `ME` as relay `0`. Shift `algebra.rs`'s test relay IDs to `>= 1`, regenerate `Vectors.agda` and `ClaimVectors.agda` (`ROUTE_VECTORS=write`), and verify with `just test route-proof`.
- Run `just check` and `just api-diff --deny rust`.

Public API: unpublished `kixel-net 0.1.0` only (exempt in `version.json`; `moq-net` does not publicly re-export `route`). Wire: none.

## Closes

- [#11174](https://github.com/moq-dev/moq/issues/11174)

## Related

- [Clean up kixel-net extraction regressions, verify paths, and leaked helpers](/quest/0.22.x/kixel-net-extraction-cleanups.md) - moves `verify/route-algebra` under `rs/kixel-net/verify/`
- [Route algebra Rust proof](/quest/0.22.x/route-algebra-rust-proof.md) - builds on the route-algebra proofs
