# [S] Run scoped API diff in just ci (and in parallel in the merge queue)

## Goal

`just ci` against `main` runs the same scoped API diff as the merge queue while `version.json` has `phase == "additive"`, from one shared phase check, runs it in its own parallel lane when `CHECK_PARALLEL_RUST=1` (as on the merge queue's 64-core runner), and `CONTRIBUTING.md` says so.

## Plan

`.github/workflows/queue-build.yml` (lines 180-204) runs `just api-diff --deny --changed="$BASE"` strictly sequentially after `Check` on `main` while `version.json`'s `phase` is `additive`, and `just ci` (`justfile:117` -> `sh/dispatch.sh`) does not run it at all. That lets API breaks pass locally and adds sequential wall time in the merge queue (folded 2026-12-24 from [moq-dev/moq#13750](https://github.com/moq-dev/moq/issues/13750): in run `51700979728`, `Check` took 316 s and `API diff` took 110 s, 25% of 437 s total wall time across ~2,620 queue builds/30d).

1. **Share one phase check**:
   - Extract a single helper (e.g., in `sh/api-diff/`) that reads `.phase` from `version.json` (tolerating a missing `version.json` on `release`) so `sh/dispatch.sh` and `.github/workflows/api-diff.yml` check the additive phase through one path. Keep the inline phase check in `.github/workflows/queue-build.yml`'s `release` branch (since `queue-build.yml` runs from `main` against `release` trees that lack new scripts until the next cut; only drop the inline check there after a cut carries the helper to `release`).
2. **Run scoped API diff in `just ci` with its own parallel lane (`sh/dispatch.sh`, `sh/api-diff/`)**:
   - Add a `strict` `api_diff` module in `sh/dispatch.sh` with `lane=rust parallel=api_diff` (matching `rs_cross` and `rs_send_depth` at lines `195-199`, so local low-core `just check` skips it, low-core `just ci` serializes it in `lane=rust`, and `CHECK_PARALLEL_RUST=1` on the 64-core merge-queue runner runs it concurrently with `rs` / `Check`). It invokes `just api-diff --deny --changed="$CHANGED_BASE"` when `phase == "additive"` and the run is scoped against `main` (not `--all`). `sh/api-diff/scope.py` already returns nothing when no published surface is touched.
   - Isolate `api_diff`'s Cargo target directory when running under `parallel=api_diff`: `sh/dispatch.sh:106-107` requires parallel Rust lanes not to share a Cargo target directory, while `sh/api-diff/run.sh` (`cargo doc` into `$target/doc`) and `sh/api-diff/ffi.sh` (`cargo check -p libmoq`, `cargo build-ffi`) currently build in the default `target/`. Point `api_diff`'s Cargo commands at a dedicated target directory (e.g., `target/api-diff-build`, alongside existing `target/api-diff-baseline` and `target/api-diff-lanes`) so it never contends on or clobbers `rs`'s `target/` when running in parallel.
   - Before finalizing, measure cold and warm runtime for a `moq-net` edit locally (and with `CHECK_PARALLEL_RUST=1`) and verify baseline caching (`$XDG_CACHE_HOME/moq-api-diff/`) keeps repeat `just ci` runs fast.
   - Ensure local prerequisites (network access, fetched `origin/release`, and a GitHub token for FFI release assets) fail loud with clear messages when missing rather than silently skipping.
3. **Drop the duplicate `main` step from the merge queue** (`.github/workflows/queue-build.yml`):
   - Because `queue-build.yml`'s `Check` step already runs `just ci "$BASE"` for `main` groups and candidates (with `CHECK_PARALLEL_RUST=1` active on the 64-core runner), add `GH_TOKEN: ${{ github.token }}` to `Check` (needed by `sh/api-diff/ffi_baseline.py` when `ffi` is selected) and remove the `main` branch of the separate `API diff` step so `main` runs the diff in parallel inside `Check` and never twice. Keep the `release` branch in `queue-build.yml` and keep uploading `target/api-diff/` on failure when present.
4. **Update docs** (`CONTRIBUTING.md`):
   - Update `CONTRIBUTING.md` (around line 58 / `Landing gate`) to document that `just ci` runs the scoped API diff during the additive phase and notes its local prerequisites when published surfaces change.
5. **Verify**: run `just gh test` (including `sh/api-diff/scope.test.py` and `sh/api-diff/run.test.py`), run `just check` (`actionlint`/`zizmor`), and exercise `just ci` locally (including with `CHECK_PARALLEL_RUST=1`) on both an API-touching diff and a non-API diff.

## Closes

- [#13558](https://github.com/moq-dev/moq/issues/13558)
- [#13750](https://github.com/moq-dev/moq/issues/13750)
