# [M] Split rs/moq-net/src/model/origin.rs into domain submodules

## Goal

Decompose `rs/moq-net/src/model/origin.rs` (13,647 lines, almost entirely production code) into cohesive private submodules under `rs/moq-net/src/model/origin/` (beside existing `limited.rs` and `tests.rs`), keeping every public and crate-internal API, lock invariant, and behavior identical.

Non-goals: changing origin routing, announce/withdrawal semantics, judging, or public APIs; rewriting or pruning `origin/tests.rs`.

## Plan

Child of [Split moq-net's largest production monoliths](/quest/0.22.0/split-moq-net/README.md).

Verified layout on `origin/main` (`rs/moq-net/src/model/origin.rs`, 13,647 lines; existing submodules `origin/{limited,limited_test,tests}.rs`):

- **Value types, config, and wire-encoded route metadata** (~L49-L1250): `Hop`, `Hops`, `InvalidHop`, `Cost`, `Priority`, `Incarnation`, `Config`, `lite06_churn`, `RouteInfo`, `Lane`, `RouteOptions`, `ConsumerId`, `Epochs`, `Closest`.
- **Quarantine, route entries, and visibility/horizon logic** (~L1251-L3050): `Quarantine`, `RouteEntry`, `Horizon`, `Exact`, `OriginScope`.
- **Announcement lifecycle and provenance** (~L3051-L5855): `OriginProducer`/`OriginConsumer` publish/announce state (`Announcing`, `Claim`, `AnnounceProducer`, `Provenance`).
- **Route judging and asks** (~L5856-L8213): `Judging`, `JudgeTask`, `Ask`.
- **Route table, node graph, egress, and bindings** (~L8214-L12889): `RouteTable`, `Showing`, `RouteNode`, `Changed`, `PendingBroadcast`, `Egress`, `Bindings`.
- **Public `Routes` handle and bench/test hooks** (~L12890-L13647): `Routes`, `VerdictBench`.

Steps:

1. Extract coherent private submodules under `rs/moq-net/src/model/origin/` along the domain boundaries above (for example `route_info.rs`, `scope.rs`, `announce.rs`, `judge.rs`, `table.rs`, `routes.rs`), keeping `origin.rs` as the thin module root and re-export hub so every existing external and `crate::` import path stays identical.
2. Keep previously private fields at `pub(super)` where sibling submodules need access, preserving every existing `pub` field (such as `Config::pool` at `rs/moq-net/src/model/origin.rs:131`) verbatim and never widening visibility; keep every `#[cfg(feature = "async")]` / `#[cfg(test)]` gate intact, and avoid introducing circular helper leaks between submodules.
3. Keep every submodule focused and readable (no single residual file left as a multi-thousand-line catch-all).
4. Verify with `just ci` and `just api-diff --deny` (confirming `moq-net` is `unchanged`).

Public API: none. Wire: none.
