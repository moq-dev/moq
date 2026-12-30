# [S] Remove exclude_nested and exclude_nested_exact from rattle/scope_view and route_node

## Goal

Delete `nested`, `nested_exact`, and the `allows_routing` vs `allows_all` split from `rattle/scope_view`, `rattle/route_node`, and `rattle/route_cases` (along with their MIR specs and proofs), keeping prefix-scoped `exclude_hidden`. Those nested-exclusion rules existed solely for `moq-relay`'s per-level `.stats` broadcasts, which are retired in `0.23` ([relay-drop-stats-publishing.md](/quest/0.23/relay-drop-stats-publishing.md)), so removing them before [cutover-rs.md](/quest/0.23/moq-net-redesign/cutover-rs.md) avoids carrying dead exclusion plumbing into the Rattle cutover.

Non-goals: modifying `rs/moq-net` or `rs/moq-relay` (handled in [relay-drop-stats-publishing.md](/quest/0.23/relay-drop-stats-publishing.md) and [stats-single-node-simplification.md](/quest/0.23/stats-single-node-simplification.md)), or removing prefix-scoped `exclude_hidden` (still used by `grant.publish.exclude_hidden`).

## Plan

Decided 2026-12-30 (maintainer, `/quest-plan`): ✅ delete `exclude_nested` and `exclude_nested_exact` across `rs/moq-net` and `rattle/scope_view` as part of retiring per-level `.stats` in `0.23` (rejected: leaving dead `nested`/`nested_exact` and `allows_routing` rules in `rattle/scope_view` and `rattle/route_node`).

Implementation:

1. **`rattle/scope_view` (`src/scope.rt`, `specs/Lib.antt`, `proofs/Invariants.antt`, `proofs/Matchers.antt`):**
   - Remove `nested` and `nested_exact` from `Rules` and `Layer`, plus `occurs_one`, `occurs_any`, `ends_one`, `ends_any`, `Layer::is_routing`, and `Scopes::allows_routing`.
   - Remove `RoutingLayer`, `RoutingStands`, `occurs_segs`, `occurs_any`, `ends_segs`, and `ends_any` from `specs/Lib.antt` (folding `WholeLayer` directly), remove `scope-occurs_*`, `scope-ends_*`, and `scope-impl-Scopes-allows_routing` from `proofs/Invariants.antt`, and remove the `occurs_one`/`occurs_any`/`ends_one`/`ends_any` proof sections (`Matchers.antt:80-88,302-492`) from `proofs/Matchers.antt`.
   - Preserve prefix-scoped `hidden_excluded` (`exclude_hidden`) and its `hides` specs/proofs intact.
2. **`rattle/route_node` (`src/peers.rt`):**
   - Replace `scopes.allows_routing(publish)` with `scopes.allows_all(publish)` at `rattle/route_node/src/peers.rt:171,404`.
3. **`rattle/route_cases` (`src/exclusions.rt`, `src/main.rt`, `tests/model.rs`):**
   - Remove `nested` and `nested_exact` unit and scripted test cases while keeping all prefix-scoped `exclude_hidden`, dynamic scope monotonicity, and relay-link checks green.
4. **Prove, refresh MIR hashes, and upload:**
   - Run `snek prove --write` then `snek prove --check` on Linux (`x86_64` or `aarch64`) per `rattle/AGENTS.md` (refreshing MIR hashes across `scope_view`, `route_node`, `route_cases`, `bridge_cases`, `ietf_cases`, `lite07_cases`, `lite08_cases`, and `parity`), upload updated MIR objects via `snek upload`, and verify `snek upload --check`, `just rattle`, `just rattle-rust`, and `just ci`.

Public API: none (internal `rattle/` crates ahead of `cutover-rs.md`). Wire: none.

## Role

- advice - Rattle MIR spec/proof cleanup aligned with [moq-net-redesign](/quest/0.23/moq-net-redesign/README.md)

## Required

- [Remove stats broadcast publishing from moq-relay and demo/web](/quest/0.23/relay-drop-stats-publishing.md) - removes `moq-relay`'s per-level `.stats` calls to `exclude_nested`/`exclude_nested_exact`
- [Simplify moq-net::stats, moq-stats, and @moq/stats to single node-wide views](/quest/0.23/stats-single-node-simplification.md) - removes `origin::Producer::{exclude_nested, exclude_nested_exact}` so Rattle never drops `nested`/`nested_exact` ahead of a remaining Rust caller

## Related

- [Cut rs/moq-net and rs/moq-wire over to native Rattle core and delete legacy engine](/quest/0.23/moq-net-redesign/cutover-rs.md) - requires this quest before cutting `rs/moq-net` over to `rattle/scope_view` and `rattle/route_node`

## Hosts

- linux - `snek prove --write`, `snek prove --check`, and `snek upload` run on Linux (`x86_64` or `aarch64`)
- x86_64
- aarch64
