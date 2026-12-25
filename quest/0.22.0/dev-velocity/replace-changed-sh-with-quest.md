# [S] Replace sh/changed.sh with quest changed

## Goal

Every caller, test, and reference to `sh/changed.sh` uses `quest changed` (landed upstream in [kixel-ai/quest#2579](https://github.com/kixel-ai/quest/pull/2579)), and `sh/changed.sh` plus `sh/changed.test.py` are deleted, unifying diff base resolution with `quest test`.

Non-goals: changing how `quest changed` resolves bases or filters paths; changing CI selection semantics outside replacing `sh/changed.sh` invocations.

## Plan

`quest changed [base]` supports `--base`, `--merge-base`, an empty base argument, `$QUEST_LAND_BASE`, `stable` upstreams, `[repo] merge` fallback in `quest.toml`, `-z`, and `--offline`. Today `flake.lock` pins `kixel-ai/quest` at `5ca6f8e2f526be3ce4ded60a8007f51839a92676`, which predates [kixel-ai/quest#2579](https://github.com/kixel-ai/quest/pull/2579).

Once `## Waiting` clears:

1. **Migrate all callers from `sh/changed.sh` to `quest changed`** (using `sh/quest.sh changed` where scripts invoke Quest through the host wrapper, or `quest changed` inside the dev shell, matching existing repo convention):
   - `rs/justfile:504,508`
   - `sh/api-diff/scope.py:161-162`
   - `sh/dispatch.sh:75-78`
   - `sh/large-files.sh:8,19,40`
   - `sh/migrate.sh:16,22`
   - `sh/rs/platform.sh:16`
   - `test/interop/run.sh:15`
2. **Delete `sh/changed.sh` and `sh/changed.test.py`** and remove `sh/changed.sh` / `sh/changed.test.py` entries from `quest.toml:377,383,389,433,535,617` (note: [decouple-dispatch-registries-and-quest-toml.md](/quest/0.22.0/dev-velocity/decouple-dispatch-registries-and-quest-toml.md) may have already grouped `quest.toml`'s tooling tasks and split `sh/dispatch.sh`).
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
   - `quest/0.22.0/dev-velocity/decouple-dispatch-registries-and-quest-toml.md:25` and `quest/0.24/batch-count.md:21` if those quests are still open.
5. **Verify**:
   - Confirm `rg "changed\.sh"` finds zero remaining references.
   - Run `just gh test`, `sh/dispatch.sh check --query`, and `just ci`.

Public API: none. Wire: none.

## Waiting

- kixel-ai/quest: cut a `quest` release including [kixel-ai/quest#2579](https://github.com/kixel-ai/quest/pull/2579) (`quest changed`), bump `flake.lock`'s `quest` input past `5ca6f8e2f526be3ce4ded60a8007f51839a92676`, and upgrade the Windows host `quest` binary invoked by `sh/quest.sh`.

## Closes

- [#14104](https://github.com/moq-dev/moq/issues/14104)

## Related

- [Auto-discover tooling tests/benches, split sh/dispatch.sh and rs/justfile, and group quest.toml tooling tasks](/quest/0.22.0/dev-velocity/decouple-dispatch-registries-and-quest-toml.md) - also edits `sh/dispatch.sh` and `quest.toml`
