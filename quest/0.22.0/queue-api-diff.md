# [M] Run diff-scoped api-diff in main's merge queue during additive phase

## Goal

`main`'s merge queue runs a diff-scoped `just api-diff --deny` whenever `version.json` has `phase == "additive"`, skipping runs that touch no published Rust, JS, or FFI surface and keeping serial queue latency low via per-crate/package scoping and persistent baseline caching.

## Plan

Decided 2026-12-07 (maintainer, `/quest-import` of [moq-dev/moq#11037](https://github.com/moq-dev/moq/issues/11037)):
- ✅ Gate `main`'s merge queue in `0.22.x` while `version.json` has `phase == "additive"` so breaking PRs are refused before merge instead of waiting for Nightly (rejected: deferring to `0.22.x-later`; closing and relying on Nightly `api-diff.yml`).
- ✅ Scope `sh/api-diff/run.sh` to changed published crates plus transitive published dependents (Rust) and changed packages (JS/FFI), with persistent runner baseline caching and fail-closed retries on network errors (rejected: whole-backend `rust`/`js`/`ffi` scanning on every change).

Implementation guidance:
- Extend `sh/api-diff/run.sh` (and `sh/api-diff/ffi.sh`) with a scoped mode (for example `--changed <base>` or explicit crate/package selectors) that inspects the git diff against the merge-group base, scoping strictly by publication status and dependency reachability (do not skip `version.json` `exemptions.*` or `groups.*` members, which only govern shared minor versioning, so independently versioned packages such as `@moq/qmux`, `kuic`, and `kio` stay covered just like Nightly `api-diff`):
  - **Rust**: map changed files to every published workspace library crate (`publish != []`) plus its transitive published dependents; skip Rust if none changed.
  - **JS**: map changed files under `js/` to every published `@moq/*` package (including independently versioned ones such as `@moq/qmux`) plus its workspace dependents; skip JS if none changed.
  - **FFI**: run `ffi.sh` only when `rs/libmoq`, `rs/moq-ffi`, or their transitive workspace crates changed.
- Cache downloaded crates.io baselines and `libmoq` / `moq-ffi` release header baselines on persistent runners (keyed by crate/tag version) and retry transient HTTPS failures before failing closed (never silently passing on a network error).
- Update `.github/workflows/queue-build.yml` (around lines 87-100) so `API diff` runs on `refs/heads/release` (as today) and also on `refs/heads/main` when `jq -r '.phase // empty' version.json` equals `additive`.
- On `main`, scope by the merge-group base but keep the published-API baseline on `origin/release` (do not pass the merge-group base as `API_DIFF_BASE`, which renders the old JS API from `main` and would flag removing a never-shipped export).
- Add unit tests for the scoping selector (including independently versioned published packages such as `@moq/qmux`, transitive published dependents, unpublished crates, and doc/quest-only diffs that skip all three backends).

Public API: none. Wire: none.

## Closes

- [#11037](https://github.com/moq-dev/moq/issues/11037)
