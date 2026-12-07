# [M] Remove deprecated public APIs

## Goal

Every deprecated public API across Rust (`#[deprecated]`), TypeScript (`@deprecated`), bindings/FFI (`moq-ffi`, `libmoq`, and hand-written wrappers), CLI flags, config keys, and environment variables whose replacement shipped in an earlier published release is removed during the `api` phase, with callers and tests updated and each breaking removal listed in the PR's `## Impact` for the cut's `MIGRATE.md` audit.

## Plan

Recurs once per semver-breaking release cycle (while `version.json` `phase = "api"` is open):

- **Scope**: search the workspace for `#[deprecated]`, `@deprecated`, and deprecated FFI/CLI/config/env surfaces. Remove each item whose replacement has already shipped in a published release (`origin/release` / published crates and packages). Leave newly added deprecations whose replacement has not yet shipped in a release, and keep items explicitly excluded below unless the maintainer decides to retire them.
- **Independent version lines**: `kio`, `kio-macros`, `kongest`, `kuic`, `kuic-sock`, `qmux`, and `@moq/qmux` carry their own version lines ([RELEASE.md](/RELEASE.md#versions)); coordinate removals there with their own breaking version bump (or leave tracked in their breaking quest when deferred).
- **Exclusions**: hidden deprecated CLI spellings (`--client-*`, `--server-*`, legacy relay auth fields) that exist solely to fail with migration guidance remain kept on purpose unless explicitly retired.
- **Verification**: update all in-repo callers, examples, bindings, and tests; mark the PR title with `!`, list every removed API and its replacement under `## Impact` (leaving `MIGRATE.md` edits to the release cut as `sh/migrate.sh` enforces), and run full local checks plus `just test interop --all` when wire, `moq-ffi`, or gateway surfaces change.
- **Next run**: the PR that finishes a run deletes this quest with `quest rm` and recreates `remove-deprecated-apis.md` in the next breaking cycle's milestone (`m4` under the `m0`-`m5` layout, or the next breaking minor such as `0.24.0` under version-named milestones), gated on that cycle's `phase = "api"` (`## Parked` until `phase = "api"` opens or placed inside that parked breaking milestone) and requiring the current cycle's release cut. Carry forward only intentionally retained exclusions; findings and removals stay in the PR body. Recurrence continues for as long as the repository ships semver-versioned public APIs.

## Parked

- until `version.json` `phase = "api"` opens for the next breaking release cycle (drop this section once moved into a parked breaking milestone such as `0.23.0`)

## Required

- [Release cut](/quest/m3/release/cut.md) - the `0.22.0` release ships before removing APIs deprecated during the next additive cycle
