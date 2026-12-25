# [S] Diff private features enabled by published sibling crates in api-diff

## Goal

`just api-diff --deny` fails when a private-feature API that a published sibling crate enables breaks compatibility with that sibling's released version.

Non-goals: pinning sibling crates with exact `=` version requirements (which forces lockstep releases), checking dev-only/internal private features (`_fuzz`, `_model`, `_sim`, `_manual`, `_test`, `_bench`, `_probe`, `_ablation`, `_multipath`, `_retransmits`), or covering CLI flags/SDK floors (tracked in [api-diff-cli](/quest/0.24/api-diff-cli.md) and [api-diff-sdk-floors](/quest/0.24/api-diff-sdk-floors.md)).

## Plan

Decided 2026-12-24 (`/quest-import` triage of [#13634](https://github.com/moq-dev/moq/issues/13634)): ✅ check private (`_*`) features that published sibling crates enable under compatible version ranges in `just api-diff --deny`, rather than forcing exact `=` sibling pins or fixing only `transport::web::Recv` (which a separate inline fix PR restores without closing `#13634`).

### Root cause

`sh/api-diff/run.sh:151-156` and `:264-275` strip every `_`-prefixed feature from both the current and baseline `rustdoc` JSON builds (documenting crates with private features alone via `sh/api-diff/isolated.py`). That hides breaking changes to private-feature APIs that published workspace siblings depend on with caret (`^`) ranges: for example, `moq-tokio` and `moq-uring` enabling `moq-net/_web`, plus the other published sibling private-feature edges currently in the workspace:

- `moq-archive` -> `moq-net` (`_archive`)
- `moq-auth` -> `moq-net` (`_loopback`, via default `client` feature)
- `moq-cli` (published binary) -> `moq-net` (`_relay`)
- `moq-gst` -> `moq-tokio` (`_plugin`)
- `moq-net` -> `kixel-net` (`_kixel`, `_wire`)
- `moq-relay` -> `kixel-net` (`_kixel`), `moq-net` (`_kixel`, `_loopback`), `moq-stats` (`_relay`), `moq-tokio` (`_kixel`, `_relay`)
- `moq-tokio` -> `kuic` (`_quiesce`), `moq-net` (`_loopback`, `_web`)
- `moq-uring` -> `kuic` (`_quiesce`, optional), `moq-net` (`_web`)

### Implementation

1. **Resolve sibling-enabled private features (`sh/api-diff/run.sh`, with a small Python helper if cleaner)**:
   - Fetch the crates.io sparse-index metadata for every published workspace crate (`publish != []`, including published binaries such as `moq-cli` so their dependencies on published library crates are not missed).
   - For each published crate's selected baseline release (latest non-yanked non-prerelease version, or `at_cut` under `--since-minor`), inspect its index `deps` (normal and build dependencies only, excluding `dev`) and any public features that forward `dep/_*` or `dep?/_*`.
   - Drop the test/bench/internal feature names excluded in Non-goals (`_fuzz`, `_model`, `_sim`, `_manual`, `_test`, `_bench`, `_probe`, `_ablation`, `_multipath`, `_retransmits`) even when a sibling's public feature forwards one (such as `moq-stats/bench -> moq-net/_fuzz`, `moq-relay/jemalloc -> moq-uring/_probe`, or `moq-ffi/testing -> moq-tokio/_manual`), so internal test/fuzz hooks never fail `just api-diff --deny`.
   - Whenever a sibling's dependency on published library crate `X` uses a compatible version requirement (not an exact `=` pin that prevents Cargo from resolving a newer patch of `X`), record every remaining `_*` feature it enables on `X` as part of `X`'s sibling compatibility surface.
2. **Include sibling-enabled private features in `rust()` (`sh/api-diff/run.sh:218-346`)**:
   - Document `X` on both the current and baseline sides with `public ∪ sibling_private` instead of `public` alone, while keeping `X` isolated via `sh/api-diff/isolated.py` whenever `X` defines any *other* private features (such as `_fuzz` or `_model`) so test/fuzz features are never unified in.
   - If a released sibling enables `X/_f` and the current workspace deleted `_f` from `X`'s manifest, report `break` cleanly with the missing feature name instead of failing `cargo doc` on an unknown feature.
   - Pass the same `public ∪ sibling_private` feature list into `source_features[$lib]` (used by `reexports.py` at `:222` and `:402`) and include it in the baseline cache key (`keys[i]` at `:279`) and `script_hash` (if a helper file is added) so cached baselines never mix feature sets.
   - Keep the existing `X` -> `_X` privatization logic for features that are *not* enabled by any released sibling; if a sibling's released version enabled public `X` and the crate renamed it to `_X`, that stays a break.
3. **Tests (`sh/api-diff/run.test.py`, `quest.toml`, `sh/gh/test.txt`)**:
   - Extend `sh/api-diff/run.test.py` (building on its existing offline `HOOKED` fixture) to verify:
     - Breaking an item gated behind a `_` feature enabled by a published sibling's released version (caret req) fails `sh/api-diff/run.sh --deny`.
     - Additive changes under that sibling-enabled `_` feature pass `--deny`.
     - Deleting a `_` feature still enabled by a published sibling's released version fails `--deny`.
     - Breaking an item gated behind an unshared or dev-only `_` feature (`_private`, `_fuzz`) still passes `--deny`.
     - A sibling using an exact `=` pin does not force its private feature into the compatibility surface.
   - If a new Python helper is added under `sh/api-diff/`, ensure `sh/api-diff/scope.py` and `[tests.tooling-api-diff-run]` in `quest.toml` already cover `sh/api-diff/` and run `python3 sh/api-diff/run.test.py` and `just gh test`.

Public API: none. Wire: none.

## Related

- [Include operator-facing CLI flags, env vars, and config keys in just api-diff](/quest/0.24/api-diff-cli.md) - separate CLI/config surface in `api-diff`
- [Hold the Go, Swift, and Kotlin floors in api-diff](/quest/0.24/api-diff-sdk-floors.md) - separate SDK floor checks in `api-diff`

## Closes

- [#13634](https://github.com/moq-dev/moq/issues/13634)
