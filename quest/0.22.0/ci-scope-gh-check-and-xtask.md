# [S] Scope check gh to diff-affected invariants, batch select.test.py, and cache sh/xtask

## Goal

Eliminate ~35-42 CPU-hours/week of wasted `check gh` and `sh/xtask` overhead across local `just ci` (1,944 runs/week) and merge-queue runs (651 runs/week) without weakening any check:

1. **Diff-scope `check_gh` under `CI_STRICT`:** Currently `sh/dispatch.d/gh.sh:36` runs the entire `just gh check` unconditionally under `CI_STRICT=1`, burning 56-70 CPU-seconds on every PR - even a 1-line `quest/*.md` PR (`53173817264`: 61 CPU-s out of 65 CPU-s total). Split `check_gh` into diff-scoped groups so unrelated PRs run only the invariants their diff can affect, while `--all` (`just gate`) still runs everything.
2. **Collapse 14 separate `select.test.py` processes into one:** `sh/gh/check.txt:12-25` invokes `python3 sh/rs/select.test.py SelectTest.test_...` 14 separate times in parallel, each spawning Python, `sh/rs/reads.sh`, and `cargo metadata`. Run all 14 invariant tests in one Python process with `setUpClass`-shared `cargo metadata` and `sh/rs/reads.sh` output.
3. **Skip redundant `cargo run` in `sh/xtask`:** `sh/xtask` runs `cargo run --quiet --locked -p xtask --target-dir target/xtask -- path` on every call to `just gh check`, `just gh test`, and `just rs lint`. Cache the built `xtask` binary path behind a fast input fingerprint (`rs/xtask/`, `Cargo.toml`, `Cargo.lock`, `rust-toolchain.toml`, `.cargo/`) and `exec` the binary directly when fresh.

Non-goals: weakening workflow security checks, removing any test from `sh/gh/check.txt`, or skipping checks when any file they depend on changes.

## Plan

Prioritized 2027-01-01 (dev-cycle CPU audit, CPU-hours first): measured at 56-70 CPU-s on every single `just ci` run (2,595 local + queue runs/week = ~43 CPU-h/week).

### Steps

1. **Batch `sh/rs/select.test.py` in `sh/gh/check.txt`:**
   - Add a `setUpClass` / `@functools.cache` cache in `sh/rs/select.test.py` for `cargo metadata --locked --format-version 1 --no-deps`, `sh/rs/reads.sh`, and `dispatch_scope()` so those subprocesses run once per Python invocation instead of once per test method.
   - Replace the 14 individual `python3 sh/rs/select.test.py SelectTest.test_...` lines in `sh/gh/check.txt` with a single invocation listing those 14 test methods (or a `--check-invariants` flag on `select.test.py`), keeping `sh/gh/tooling-tests.py`'s deduplication logic (`checked = ...` at `sh/gh/tooling-tests.py:55`) accurate so the full `select.test.py` still runs under `tooling` when `sh/rs/select.sh` changes.
2. **Diff-scope `check_gh` in `sh/dispatch.d/gh.sh` (with exact input coverage):**
   - Partition `sh/gh/check.txt` by what each check actually reads so no diff can bypass an invariant it can break:
     - **Workflow & security checks** (`actionlint`, `zizmor`, `alert.sh check-coverage`, `alert.test.ts`, `workflow-security.test.ts`, `check-runs.ts`, `verify-registry.py`, `swole-pin.py`): trigger on `.github/`, `sh/gh/`, `sh/swole-pin.py`, `sh/rs/verify-registry.py`, `justfile`, `**/justfile`, `rs/manual.just`, `Cargo.toml`, `Cargo.lock`, `rs/*/Cargo.toml`, `flake.lock`, `rs/xtask/`, `sh/dispatch.d/gh.sh`.
     - **Version alignment (`python3 sh/version.py`)**: either keep running on every diff (~0.1s, zero risk) or trigger on the complete set of files `sh/version.py` reads (`version.json`, `sh/version.py`, `Cargo.toml`, `Cargo.lock`, `rs/*/Cargo.toml`, `js/*/package.json`, `package.json`, `bun.lock`, `py/*/pyproject.toml`, `pyproject.toml`, `uv.lock`, `cpp/moq/FFI_VERSION`, `cpp/moq/VERSION`, `c/moq/VERSION`, `swift/VERSION`, `go/wrapper/VERSION`, `kt/gradle.properties`, `kt/moq/build.gradle.kts`) guarded by a mechanical test asserting every path `sh/version.py` reads is covered by the trigger.
     - **Opt-in test inventory (`python3 sh/gh/test-inventory.py`)**: trigger on `rs/`, `test/`, `js/`, `sh/`, `.github/`, `justfile`, `**/justfile`, `rs/manual.just`, **and `quest/`** (because `sh/gh/test-inventory.py` validates that every quest path named in `sh/gh/test-inventory.allow` still exists in the tree, so a quest-only move/deletion must run it!). Alternatively, check `test-inventory.allow`'s quest paths inside `check_quest` or run `test-inventory.py` directly (~0.3s) on `quest/` edits without invoking `xtask`/workflow checks.
     - **Rust selector & NVIDIA path invariants** (batched `select.test.py` + `queue-nvidia-paths.test.ts`): trigger only when `rs/`, `sh/rs/`, `sh/dispatch.d/rust.sh`, `Cargo.toml`, `Cargo.lock`, `.github/workflows/queue-nvidia.yml`, or `sh/gh/queue-nvidia-paths.test.ts` changed.
   - Keep `CHECK_NVIDIA=true` reporting in `check_gh` unchanged (required by `queue.yml`).
   - Keep `--all` (`just gate`) and `CHECK_MODULES=gh` running the complete `sh/gh/check.txt`.
3. **Fast-path `sh/xtask` when fresh:**
   - Compute a lightweight fingerprint (using `git ls-files` + `stat`/hash over `rs/xtask/`, `Cargo.toml`, `Cargo.lock`, `rust-toolchain.toml`, `.cargo/`, and `rustc --version` or Nix store path) stored beside `target/xtask/.xtask.stamp` with the resolved binary path.
   - When the stamp matches and the binary is executable, `exec "$binary" "$@"` directly without invoking `cargo run`. On any mismatch or missing binary, fall through to the existing `cargo run --quiet --locked -p xtask --target-dir "$xtask_target" -- path` and refresh the stamp atomically.
4. **Tests & verification:**
   - Add dispatch tests in `sh/dispatch-query.test.py` proving:
     - A `quest/*.md`-only PR runs `test-inventory.py` (catching broken `sh/gh/test-inventory.allow` links!) and skips the heavy workflow/selector checks (`check gh` <= 2 CPU-s).
     - Editing `cpp/moq/FFI_VERSION` or any other file `sh/version.py` reads triggers `version.py` (guarded by a test tying the trigger to `sh/version.py`'s file list).
     - A workflow edit runs all workflow/policy checks, a `rs/` edit runs the batched `select.test.py` + `test-inventory.py` + `queue-nvidia-paths.test.ts`, and `--all` runs everything.
   - Add a negative-control test for `sh/xtask` confirming an edit to `rs/xtask/src/` invalidates the stamp and rebuilds.
   - Measure and report before/after CPU seconds for `just ci` on a quest-only diff and a Rust diff in `## Validation`.

Public API: none. Wire: none.

## Related

- [Reuse local check-to-ci memos, scope snapshot() per module, and preserve queue CMake trees](/quest/0.22.0/ci-reuse-local-memos-and-targets.md) - complementary local & queue CPU savings
- [Narrow queue-nvidia.yml push paths to moq-video/moq-transcode closure](/quest/0.22.0/ci-narrow-nvidia-trigger-and-coalesce.md) - shares `sh/gh/queue-nvidia-paths.test.ts`
