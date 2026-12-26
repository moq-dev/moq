# [S] Replace sh/changed.sh with quest changed

## Goal

Every caller, test, and reference to `sh/changed.sh` uses `quest changed` (landed upstream in [kixel-ai/quest#2579](https://github.com/kixel-ai/quest/pull/2579)), and `sh/changed.sh` plus `sh/changed.test.py` are deleted, unifying diff base resolution with `quest test`.

Non-goals: changing how `quest changed` resolves bases or filters paths; changing CI selection semantics outside replacing `sh/changed.sh` invocations.

## Plan

`quest changed [base]` supports `--base`, `--merge-base`, an empty base argument, `$QUEST_LAND_BASE`, `stable` upstreams, `[repo] merge` fallback in `quest.toml`, `-z`, and `--offline`. Today `flake.lock` pins `kixel-ai/quest` at `7248306aa0b4ee346a2610e15f11fad87df0eb2e`, which predates [kixel-ai/quest#2579](https://github.com/kixel-ai/quest/pull/2579) (`quest changed`).

0. **Bump `flake.lock`'s `quest` input** to `e23109528a6149c357fb540a6ae709befda4f883` (`v0.39.35`, containing [kixel-ai/quest#2579](https://github.com/kixel-ai/quest/pull/2579)) or later (the Windows host already runs `quest 0.39.35`), and confirm `quest changed --help` works inside the dev shell.
1. **Migrate all callers from `sh/changed.sh` to `quest changed`** (using `sh/quest.sh changed` where scripts invoke Quest through the host wrapper, or `quest changed` inside the dev shell, matching existing repo convention):
   - `rs/justfile:460,464`
   - `sh/api-diff/scope.py:161-162`
   - `sh/dispatch.sh:76-79`
   - `sh/large-files.sh:8,19,40`
   - `sh/migrate.sh:16,22`
   - `sh/rs/platform.sh:16`
   - `test/interop/run.sh:15`
2. **Delete `sh/changed.sh` and `sh/changed.test.py`** and remove the `sh/changed.sh` entry from `quest.toml`'s `tooling-api-diff` task.
3. **Update test fixtures and harnesses that stub or copy `sh/changed.sh`**:
   - `sh/api-diff/scope.test.py:150`
   - `sh/dispatch-query.test.py:66`
   - `sh/js/workspace.test.py:64`
   - `sh/large-files.test.py:22`
   - `sh/migrate.test.py:22`
   - `test/interop/staging.test.py:206`
4. **Update remaining prose references**:
   - `RISK.md:37`
   - `.github/ci-selection-audit.md:57`
   - `quest/0.24/batch-count.md:21` if that quest is still open.
5. **Verify**:
   - Confirm `rg "changed\.sh"` finds zero remaining references.
   - Run `just gh test`, `sh/dispatch.sh check --query`, and `just ci`.

Public API: none. Wire: none.

## Closes

- [#14104](https://github.com/moq-dev/moq/issues/14104)
