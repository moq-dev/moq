# [S] Flag changed Rust return types in api-diff

## Goal

`just api-diff --deny rust` flags a changed public Rust function, inherent method, or trait method return type (including `async fn` `Future::Output`, such as `moq_rtsp::Client::pull` changing from `Result<End>` to `Result<(End, Finished)>`) as a `break`, backed by unit tests on rustdoc JSON fixtures and documented limits for remaining signature checks left to `cargo-semver-checks`.

Non-goals: building a full Python type-checker for parameter types, generic bounds, or `where` clauses (high false-positive risk); blocking `0.23.0` (queued for `0.23.x` once `phase = "additive"` resumes).

## Plan

Decided 2026-12-28 (maintainer, `/quest-import`): ✅ add a conservative rustdoc-JSON return-type comparison helper in `sh/api-diff/` under `quest/0.23.x/` (rejected: a doc-only `[XS]` fix leaving return-type breaks unchecked; a full parameter-and-generics Python type-checker with high false-positive risk).

### Context

- `sh/api-diff/run.sh:431-447, 527-532`: `semver_check()` delegates Rust break detection exclusively to `cargo-semver-checks` (`0.51.0` in `flake.nix:183`). `cargo-semver-checks` currently only checks `*_now_returns_unit` and misses general return-type and `async fn` output changes, allowing `moq_rtsp::Client::pull` (`rs/moq-rtsp/src/client.rs:238-242`, [#14750](https://github.com/moq-dev/moq/pull/14750)) changing `Result<End>` -> `Result<(End, Finished)>` to report `unchanged`.
- `sh/api-diff/rustdoc-additions.py:22-119` and `sh/api-diff/reexports.py:1-120` already traverse public importable paths, resolve re-exports, and render rustdoc JSON types cleanly.

### Changes

1. **Add a conservative rustdoc-JSON return-type check in `sh/api-diff/`**:
   - Add a Python helper (reusing the public-path walk and canonicalization patterns from `sh/api-diff/rustdoc-additions.py:22-119` and `sh/api-diff/reexports.py:1-120`) that compares baseline vs. current rustdoc JSON for every public function, inherent method, and trait method present in both sides.
   - Extract each signature's output type (including `async fn`'s `header.is_async` / `impl Future<Output = ...>` representation in rustdoc JSON) and canonicalize same-crate re-exports and local type aliases (e.g., `crate::Result<T>` vs. `std::result::Result<T, crate::Error>`) as well as harmless lifetime-name differences so semantically identical return types do not false-positive.
   - Treat concrete output-type changes as a `break`, and stay conservative (avoid guessing) on exotic or unresolvable type forms so clean crates never false-fail.
2. **Wire into `sh/api-diff/run.sh` and `quest.toml`**:
   - Call the helper in `sh/api-diff/run.sh:431-447` when `cargo-semver-checks` exits `0` (and for verified relocated re-export views at lines 477-497), upgrading `unchanged` / `re-exported` to `break` with a clear per-item diff when any public return type changed.
   - Confirm `[tests.tooling-api-diff]` (`quest.toml:340-371`) runs the new unit test file.
3. **Tests and documentation**:
   - Add a `sh/api-diff/*.test.py` suite with minimal baseline/current rustdoc JSON fixtures covering:
     - `async fn pull(...) -> Result<End>` changing to `Result<(End, Finished)>` (reported as `break`);
     - synchronous free function, inherent method, and trait method return-type breaks;
     - unchanged return types, re-exported/type-aliased equivalents, and benign lifetime renames (no false positives).
   - Document the remaining `cargo-semver-checks` signature blind spots (e.g., parameter-type changes and trait-bound tightening) in `RELEASE.md` and `CONTRIBUTING.md`.
   - Run `just gh test --all tooling-api-diff` and `just check`.

Public API: none. Wire: none.

## Closes

- [#14754](https://github.com/moq-dev/moq/issues/14754)

## Related

- [Hold the Go, Swift, and Kotlin floors in api-diff](/quest/0.24/api-diff-sdk-floors.md) - sibling `sh/api-diff` coverage expansion
