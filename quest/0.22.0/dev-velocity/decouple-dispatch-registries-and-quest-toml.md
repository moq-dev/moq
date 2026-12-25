# [M] Auto-discover tooling tests/benches, split sh/dispatch.sh and rs/justfile, and group quest.toml tooling tasks

## Goal

Eliminate recurring parallel-agent merge conflicts and full-repo `--all` fallback storms in `sh/dispatch.sh`, `rs/justfile`, `sh/gh/test.txt`, `sh/gh/nightly.sh`, and `quest.toml` by auto-discovering tooling tests and nightly benchmarks, splitting orchestration files by scope, and collapsing the 59 per-script `[tests.tooling-*]` entries in `quest.toml` into 1–3 grouped tasks.

Non-goals: changing which tests or nightly benchmarks execute; changing Quest itself upstream (`kixel-ai/quest`); altering public APIs or runtime code.

## Plan

Decided 2026-12-25 (maintainer, `/quest-plan` merge-conflict audit): ✅ auto-discover `sh/gh/test.txt` (`*.test.{py,ts,sh}`) and `sh/gh/nightly.sh` benches, split `sh/dispatch.sh` into `sh/dispatch.d/` and `rs/justfile` into core vs `rs/manual.just`, and collapse the 59 `[tests.tooling-*]` entries in `quest.toml` into 1–3 grouped tasks (rejected: filing an upstream `kixel-ai/quest` glob-task issue while keeping 59 entries; splitting only `rs/justfile` + `sh/dispatch.sh`).

90-day git archaeology baselines: `sh/dispatch.sh` edits triggered **137 full `--all` fallbacks**, `rs/justfile` edits triggered **253 full-workspace Rust `ALL` fallbacks**, and `quest.toml` + `sh/gh/test.txt` + `sh/gh/nightly.sh` required hand-editing central registries on every new tooling test or benchmark.

Implementation:

1. **Auto-discover tooling tests (retire hand-maintained `sh/gh/test.txt`)**:
   - Extend the existing diff-based selector `sh/gh/tooling-tests.py` (preserving its per-diff selection behavior and `sh/gh/tooling-tests.test.py`) with a discovery mode (e.g. `--list`) scoped strictly to explicit tooling roots: `sh/` (recursive), non-recursive top-level `bench/`, `infra/maven/`, and non-recursive top-level `infra/go/` (skipping any subdirectory carrying its own `package.json`, such as `bench/browser/` and `infra/go/src/`, which belong to Bun packages), plus explicit harness entries `test/smoke/runner.test.py` and `test/interop/staging.test.py`, excluding tests already claimed by `sh/gh/check.txt` (`sh/gh/alert.test.ts`, `sh/gh/workflow-security.test.ts`) and never globbing `js/`, `demo/`, `doc/`, or media suites under `test/`.
   - Update `rs/xtask` (`just gh test`), `sh/gh/test-inventory.py`, and `sh/quest-tasks.test.py` to consume `sh/gh/tooling-tests.py --list` instead of `sh/gh/test.txt`, and verify **exact set equality** (neither missing nor extra tests) against the retired 59-entry `sh/gh/test.txt` list.
2. **Auto-discover nightly benchmarks in `sh/gh/nightly.sh`**:
   - Replace hand-maintained Rust and JS benchmark lists in `sh/gh/nightly.sh` with discovery from `cargo metadata` (workspace `[[bench]]` targets / bench metadata) and `js/*/bench/*.ts` globs so adding a benchmark never collides in `sh/gh/nightly.sh`.
   - Verify the discovered set matches current nightly runs and passes `sh/gh/test-inventory.py`.
3. **Split `sh/dispatch.sh` into core runner + `sh/dispatch.d/*.sh`**:
   - Extract domain module registrations and runners out of monolithic `sh/dispatch.sh` into focused `sh/dispatch.d/<domain>.sh` files (e.g., `rust.sh`, `js.sh`, `ffi.sh`, `docs.sh`, `nix.sh`, `gh.sh`) sourced in registration order.
   - Narrow the root-orchestration `--all` fallback check (`sh/dispatch.sh:79`) so only edits to core dispatch/selection plumbing (`justfile`, `sh/dispatch.sh`, `sh/changed.sh`, `sh/local.{sh,ts}`) widen to `--all`, while editing `sh/dispatch.d/<domain>.sh` selects only the module(s) defined in that file.
   - Update `sh/dispatch-query.test.py` and `sh/quest-tasks.test.py` to cover per-file selection without `--all`.
4. **Split `rs/justfile` into core CI/check recipes and `rs/manual.just`**:
   - Keep CI/check/lint/test recipes in `rs/justfile` and move ad-hoc/manual recipes (profiling, fuzzing, Kani, Verus, coverage, manual bench/packaging helpers) into `rs/manual.just`, imported via `import 'manual.just'` so every `just rs <recipe>` CLI invocation stays identical.
   - Update `sh/rs/select.sh` and `sh/rs/select.test.py` so edits to `rs/manual.just` do not widen Rust selection to `ALL`.
5. **Group `[tests.tooling-*]` tasks in `quest.toml`**:
   - Collapse the 59 individual `[tests.tooling-*]` entries in `quest.toml` into 1–3 grouped tasks (for example by runner runtime or speed, driven by `sh/gh/tooling-tests.py`), keeping inputs accurately scoped so Quest task caching stays sound without requiring a `quest.toml` edit for every new tooling test.
   - Update `sh/quest-tasks.test.py` to enforce coverage of every discovered tooling test through the grouped tasks.
6. **Verify**:
   - Confirm `sh/dispatch.sh check --query` behaves identically before/after on existing diffs while avoiding `--all` on `sh/dispatch.d/*.sh` and `rs/manual.just` edits.
   - Run `quest check`, `just gh test`, and `just ci`.

Public API: none. Wire: none.

## Related

- [Tier local just check for fast feedback and add just rs/js fast inner loops](/quest/0.22.0/dev-velocity/local-check-tiering-and-fast-loop.md) - also edits `sh/dispatch.sh` and `rs/justfile`
- [Replace crate2nix and rs/Cargo.nix with pure-Nix Cargo and mbx cache reuse](/quest/0.22.0/dev-velocity/nix-cargo-mbx-builder.md) - removes `cargo_nix` from `sh/dispatch.sh` and `quest.toml`
