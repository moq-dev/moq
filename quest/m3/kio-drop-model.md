# [XS] Drop kio's deprecated model feature and src/model.rs

## Goal

Remove `rs/kio/src/model.rs`, the `model` feature, and their docs from `kio`, bumping `kio` to `0.8` with its migration note in the PR `Impact` section (for the release cut to carry into `rs/kio/MIGRATE.md`) pointing consumers to `kla` (`kio::model::X` -> `kla::X` as a dev-dependency). Every internal check in this repository already runs on `kla` after [moq's model checks run on kla](/quest/m3/formal-invariants/kla.md).

## Plan

Split from [moq's model checks run on kla](/quest/m3/formal-invariants/kla.md) on 2026-12-04 (during review of the milestone alignment plan): ✅ separate the breaking `kio` feature removal (which sorts into `m3` breaking after the `0.22.0` cut and requires `no-cargo-patch` before `kio` bumps to `0.8`) from migrating `moq`'s internal tests to `kla` (which is strictly test-only and sorts into `m1` internal with the rest of [formal-invariants](/quest/m3/formal-invariants/README.md)) (rejected: bundling the breaking `kio` feature removal into `kla.md`, which forces every `formal-invariants` child requiring `kla.md` out of `m1` and behind the `api` phase).

- Resume the `kio` deletion half of [moq-dev/moq#10047](https://github.com/moq-dev/moq/pull/10047) (branch `refactor/kio-model-to-kla`): delete `rs/kio/src/model.rs`, remove the `model` feature from `rs/kio/Cargo.toml`, update `rs/kio/README.md` and `rs/kio/src/lib.rs`, and regenerate `nix/Cargo.nix`.
- `kio` 0.7.0 shipped the `model` feature, so dropping it is breaking for `kio`: land during `phase = "api"` (after `0.22.0`), bump `kio` to `0.8`, and record the migration (`kio::model::X` is `kla::X`, with `kla` as a dev-dependency) in the PR `Impact` section only (leaving the `rs/kio/MIGRATE.md` edit to the release cut, as `sh/migrate.sh` enforces).

Public API: `kio` loses `model` (breaking, migration above). Wire: none.

## Required

- [moq's model checks run on kla](/quest/m3/formal-invariants/kla.md) - every in-repo `kio::model` check is migrated to `kla` before `kio` removes the feature
- [No Cargo patches](/quest/m3/no-cargo-patch.md) - until `kodecs-rtmp` stops depending on `kio` 0.7, the 0.8 bump this forces would stop the root `[patch]` matching and split the clock

## Closes

- [#10155](https://github.com/moq-dev/moq/issues/10155)
