# [S] Flag raised runtime floors in just api-diff during additive phase

## Goal

`just api-diff --deny` fails when a published package raises its minimum runtime or toolchain floor (`requires-python`, `rust-version`, or `engines`) during `phase = "additive"`, while keeping Python `>=3.11` on `0.22.x` and documenting the `>=3.11` floor in `py/moq-rs/MIGRATE.md`.

## Plan

Imported 2026-12-20 from [#12695](https://github.com/moq-dev/moq/issues/12695) (culprit: [moq-dev/moq#12670](https://github.com/moq-dev/moq/pull/12670) merged [moq-dev/moq#11817](https://github.com/moq-dev/moq/pull/11817)'s `requires-python = ">=3.11"` bump onto `release` while `just api-diff --deny` did not inspect package metadata floors).

Decided 2026-12-20 (afk, `/quest-afk`): ✅ keep Python `>=3.11` on `0.22.x` (already shipped in `moq-ffi-v0.22.5` and `moq-rs` `0.22.1`; reverting would reopen [#11817](https://github.com/moq-dev/moq/pull/11817)'s `filelock` audit hits) and document it in `py/moq-rs/MIGRATE.md` (rejected: reverting `requires-python` back to `>=3.10` on `release`).

Steps:
- Record the `>=3.11` Python requirement in `py/moq-rs/MIGRATE.md` inside a new unpublished version heading (such as `## 0.22.0 -> 0.22.1`) so `sh/migrate.sh` accepts the edit without modifying the published `## 0.5 -> 0.22` section.
- Extend `sh/api-diff/run.sh` (and a small helper under `sh/api-diff/`, plus `sh/api-diff/scope.py`) to compare minimum runtime/toolchain floors against the baseline (`origin/release` / `API_DIFF_BASE`) across published packages:
  - Python `requires-python` in `pyproject.toml` (`moq-ffi`) and `py/moq-rs/pyproject.toml` (`moq-rs`).
  - Rust `rust-version` in workspace `Cargo.toml` and published crate manifests.
  - JS `engines` in published `js/*/package.json` manifests (when declared).
  Report any raised floor as a `break` (failing `--deny`), allow unchanged or lowered floors, and ensure `--changed=BASE` runs the floor check whenever those manifests change.
- Add unit tests under `sh/api-diff/` proving raised `requires-python`, `rust-version`, and `engines` floors fail `--deny` while unchanged and lowered floors pass.

Public API: none. Wire: none.

## Closes

- [#12695](https://github.com/moq-dev/moq/issues/12695)
