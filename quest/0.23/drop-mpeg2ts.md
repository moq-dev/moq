# [XS] Drop mpeg2ts dependency and From impl from moq-mux

## Goal

`moq-mux` removes the unused `impl From<mpeg2ts::Error> for container::ts::Error` and drops `mpeg2ts` from `rs/moq-mux/Cargo.toml` and `Cargo.lock` once `version.json` opens `phase = "breaking"`.

Non-goals: changing any runtime MPEG-TS behavior (internal usage already moved to `kodecs-mpegts`).

## Plan

[kodecs-mpegts](/quest/0.22.x/kodecs-mpegts.md) moves all internal MPEG-TS parsing, scheduling, and packet writing in `moq-mux` and `moq-cli` onto `kodecs-mpegts` during `phase = "additive"`, leaving `mpeg2ts` in `rs/moq-mux/Cargo.toml` solely so the shipped public `impl From<mpeg2ts::Error> for ts::Error` (`rs/moq-mux/src/container/ts/error.rs:109`) does not break `just api-diff --deny` on `0.22.x`.

In `0.23` (`phase = "breaking"`):
1. Delete `impl From<mpeg2ts::Error> for Error` from `rs/moq-mux/src/container/ts/error.rs`.
2. Remove `mpeg2ts` from `rs/moq-mux/Cargo.toml`, regenerate `Cargo.lock` and `rs/Cargo.nix`, and verify `mpeg2ts` no longer appears in the workspace dependency graph.
3. Document the removed `From<mpeg2ts::Error>` impl in the PR’s `## Impact` section for the 0.23 cut’s `rs/moq-mux/MIGRATE.md`.

Public API: breaking (removes `impl From<mpeg2ts::Error> for moq_mux::container::ts::Error`). Wire: none.

## Required

- [Adopt kodecs-mpegts in moq-mux](/quest/0.22.x/kodecs-mpegts.md) - removes all internal `mpeg2ts` usage first
