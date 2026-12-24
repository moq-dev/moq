# [S] Run scoped API diff in just ci

## Goal

`just ci` against `main` runs the same scoped API diff as the merge queue while `version.json` has `phase == "additive"`, from one shared phase check, and `CONTRIBUTING.md` says so.

## Plan

`.github/workflows/queue-build.yml` (lines 180-204) runs `just api-diff --deny --changed="$BASE"` on `main` while `version.json`'s `phase` is `additive`, but `just ci` (`justfile:117` -> `sh/dispatch.sh`) does not, so API breaks pass locally and waste merge-queue slots.

1. **Share one phase check**:
   - Extract a single helper (e.g., in `sh/api-diff/`) that reads `.phase` from `version.json` (tolerating a missing `version.json` on `release`) so `sh/dispatch.sh` and `.github/workflows/api-diff.yml` check the additive phase through one path. Keep the inline phase check in `.github/workflows/queue-build.yml`'s `release` branch (since `queue-build.yml` runs from `main` against `release` trees that lack new scripts until the next cut; only drop the inline check there after a cut carries the helper to `release`).
2. **Run scoped API diff in `just ci`** (`sh/dispatch.sh`):
   - Add a `strict` module in `sh/dispatch.sh` (so local `just check` stays fast while `just ci` / `CI_STRICT=1` runs it) that invokes `just api-diff --deny --changed="$CHANGED_BASE"` when `phase == "additive"` and the run is scoped against `main` (not `--all`). `sh/api-diff/scope.py` already returns nothing when no published surface is touched.
   - Before finalizing, measure cold and warm runtime for a `moq-net` edit locally and verify baseline caching (`$XDG_CACHE_HOME/moq-api-diff/`) keeps repeat `just ci` runs fast.
   - Ensure local prerequisites (network access, fetched `origin/release`, and a GitHub token for FFI release assets) fail loud with clear messages when missing rather than silently skipping.
3. **Drop the duplicate `main` step from the merge queue** (`.github/workflows/queue-build.yml`):
   - Because `queue-build.yml`'s `Check` step already runs `just ci "$BASE"` for `main` groups and candidates, add `GH_TOKEN: ${{ github.token }}` to `Check` (needed by `sh/api-diff/ffi_baseline.py` when `ffi` is selected) and remove the `main` branch of the separate `API diff` step so `main` does not run the diff twice. Keep the `release` branch in `queue-build.yml` and keep uploading `target/api-diff/` on failure when present.
4. **Update docs** (`CONTRIBUTING.md`):
   - Update `CONTRIBUTING.md` (around line 58 / `Landing gate`) to document that `just ci` runs the scoped API diff during the additive phase and notes its local prerequisites when published surfaces change.
5. **Verify**: run `just gh test` (including `sh/api-diff/scope.test.py` and `sh/api-diff/run.test.py`), run `just check` (`actionlint`/`zizmor`), and exercise `just ci` locally on both an API-touching diff and a non-API diff.

## Closes

- [#13558](https://github.com/moq-dev/moq/issues/13558)
