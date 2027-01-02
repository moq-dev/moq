# [S] Delete deprecated kuic::connection::mux module after rattle/qmux cutover

## Goal

Delete the deprecated hand-written `rs/kuic/src/connection/mux/*` module (`rs/kuic/src/connection/mod.rs:59`), `rs/kuic/benches/mux.rs`, and `rs/qmux/src/lib.rs:78`'s `kuic::connection::mux::Version` re-export (exporting `qmux::Version` directly from `rs/qmux` / `rattle/qmux` instead) once `0.24` opens `phase = "breaking"`, completing the retirement of the legacy Rust QMux engine.

Non-goals: changing QMux wire formats or `rattle/qmux` behavior (already cut over in [rs-cutover.md](/quest/0.23.x/rattle-qmux/rs-cutover.md)).

## Plan

Split 2027-01-01 during `/quest-plan` review of [rs-cutover.md](/quest/0.23.x/rattle-qmux/rs-cutover.md): `kuic` exports `pub mod mux` as a published crate (`groups.rust.kuic`), so deleting it during `0.23.x` `phase = "additive"` would fail `just api-diff --deny`. Keeping the cutover additive in `0.23.x` and deleting the deprecated module here in `0.24` gives both immediate single-source execution in `0.23.x` and clean deletion in `0.24`.

Steps:
1. Replace `pub use kuic::connection::mux::Version;` in `rs/qmux/src/lib.rs` with `rs/qmux`'s own `Version` type backed by `rattle/qmux`.
2. Delete `rs/kuic/src/connection/mux/*`, `pub mod mux;` in `rs/kuic/src/connection/mod.rs`, and `rs/kuic/benches/mux.rs` (plus any remaining `kuic::connection::mux` doc or workspace references).
3. Mark the PR title `!`, record the removal in `## Impact` for `MIGRATE.md`, and verify `just rs fast kuic`, `just rs fast qmux`, `just test interop --changed origin/main`, and `just ci`.

Public API: breaking removal of deprecated `kuic::connection::mux` (and `qmux::Version` re-export type identity). Wire: none.

## Required

- [Cut rs/qmux over to rattle/qmux and deprecate kuic::connection::mux](/quest/0.23.x/rattle-qmux/rs-cutover.md) - cuts `rs/qmux` onto `rattle/qmux` and removes all internal callers of `kuic::connection::mux`
