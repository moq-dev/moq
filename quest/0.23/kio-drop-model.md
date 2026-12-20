# [XS] Drop kio's deprecated model feature and src/model.rs

## Goal

Remove `rs/kio/src/model.rs`, the `model` feature, and their docs from `kio`, bumping `kio` to `0.8` with its migration note in the PR `Impact` section (for the release cut to carry into `rs/kio/MIGRATE.md`) pointing consumers to `klaw` as a dev-dependency (migration below). Every internal check in this repository already runs on `klaw` since [moq-dev/moq#10047](https://github.com/moq-dev/moq/pull/10047), so nothing here enables `kio`'s `model` feature any more.

## Plan

Split from [moq's model checks run on klaw](https://github.com/moq-dev/moq/pull/10047) on 2026-12-04 (during review of the milestone alignment plan): ✅ separate the breaking `kio` feature removal (which sorts into `m3` breaking after the `0.22.0` cut) from migrating `moq`'s internal tests to `klaw` (which is strictly test-only and sorts into `m1` internal with the rest of [formal-invariants](/quest/0.22.0/formal-invariants/README.md)) (rejected: bundling the breaking `kio` feature removal into `kla.md`, which forces every `formal-invariants` child requiring `kla.md` out of `m1` and behind the `api` phase).

- Start from [75e01ae3ca](https://github.com/moq-dev/moq/commit/75e01ae3ca798c78e1c49dd9451d0b7708f547ea), the deletion [moq-dev/moq#10047](https://github.com/moq-dev/moq/pull/10047) drafted and then reverted to take only the test migration: delete `rs/kio/src/model.rs`, remove the `model` feature from `rs/kio/Cargo.toml`, drop `"model"` from `rs/kio/verify/Cargo.toml`'s `check-cfg` list, update `rs/kio/README.md`, `rs/kio/src/lib.rs`, and `rs/kio/CHANGELOG.md`, and regenerate `rs/Cargo.nix`.
- `kio` 0.7.0 shipped the `model` feature, so dropping it is breaking for `kio`: land during `phase = "api"` (after `0.22.0`), bump `kio` to `0.8`, and record the migration (`klaw` as a dev-dependency; `kio::model::check(m)` is `klaw::checker(m).check()`, whose error is a `klaw::Error` to match as `Error::Violation(v)` beside other variants; `kio::model::find(m, goal)` is `klaw::checker(m).find(goal)`, which returns `Result<Option<Trace>, Exceeded>`; `Trace::steps` holds `Step { event, state, outputs }` instead of `(event, state)` tuples; `Explore::transition` also takes the event and its outputs; and `Explore::quiet` defaults to a `"Deadlock"` error, so a machine meant to stop overrides it, as moq-dev/moq#10047's ports do) in the PR `Impact` section only (leaving the `rs/kio/MIGRATE.md` edit to the release cut, as `sh/migrate.sh` enforces).

Public API: `kio` loses `model` (breaking, migration above). Wire: none.

## Closes

- [#10155](https://github.com/moq-dev/moq/issues/10155)
