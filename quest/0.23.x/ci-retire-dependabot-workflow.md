# [S] Retire .github/workflows/dependabot.yml in favor of quest-land --dependabot

## Goal

Remove `.github/workflows/dependabot.yml` and its repository-local classifier (`sh/gh/dependabot.py`) once central `quest-land --dependabot` is verified live for `moq-dev/moq` with matching deny rules and a canary Dependabot landing.

## Plan

Verified on `origin/main` and in `kixel-ai/quest` from [#14355](https://github.com/moq-dev/moq/issues/14355):
- Central Dependabot landing shipped in [kixel-ai/quest#2647](https://github.com/kixel-ai/quest/pull/2647) (`packages/land/src/land-dependabot.ts`, `packages/cli/src/pr/bot.ts`, `packages/land/src/options.ts`).
- `kixel-ai/quest`'s `classifyBot` (`packages/cli/src/pr/bot.ts:95-96` via `protectedHits` in `packages/core/src/paths.ts:14-17`) already hands off `.github/workflows/`, `.github/actions/`, and agent-steering files to a maintainer automatically without needing a workflow `--deny` flag.
- The `moq-dev/moq` `quest-land` watcher definition already sets `--dependabot` with `--deny '**/flake.lock'` (covering `test/smoke/flake.lock`, and also holding root `flake.lock` for maintainer review, which is slightly stricter than `sh/gh/dependabot.py:38-39`).
- Live watcher logs are not readable from this worktree, and recent Dependabot PRs ([#14283](https://github.com/moq-dev/moq/pull/14283), [#14285](https://github.com/moq-dev/moq/pull/14285)) touched `flake.lock` and merged with failing `Request landing` runs while [#14284](https://github.com/moq-dev/moq/pull/14284) (`test/smoke/flake.lock`) stayed open, which does not yet prove an automated non-denied canary Dependabot PR landed end-to-end through `quest-land --dependabot`.

Approach (once `## Waiting` clears):
1. Delete `.github/workflows/dependabot.yml`.
2. Delete `sh/gh/dependabot.py` and `sh/gh/dependabot.test.py`.
3. Remove the `dependabot` recipe at `.github/justfile:170-172`.
4. Remove the `dependabot.yml` security test at `sh/gh/workflow-security.test.ts:101-110`.
5. Run `just gh check` and `just gh test` (covering `sh/gh/workflow-security.test.ts` and `sh/gh/tooling-tests.py`) and verify no stale references to `.github/workflows/dependabot.yml` or `sh/gh/dependabot.py` remain.

Rejected alternatives:
- Deleting `.github/workflows/dependabot.yml` immediately without live canary verification: Dependabot PRs could silently stop landing if the live watcher is not yet active or misconfigured.
- Combining workflow retirement and `[land.generated].on_failure_units` scoping into one quest: blocks retiring the noisy workflow on upstream [kixel-ai/quest#2758](https://github.com/kixel-ai/quest/pull/2758).

Public API / wire: none.

## Waiting

- Maintainer (action): Confirm the live `quest-land` watcher for `moq-dev/moq` is running `--dependabot` with deny rules covering `test/smoke/flake.lock` (`kixel-ai/quest`'s `classifyBot` already protects `.github/workflows/` and `.github/actions/`, and the watcher config already sets `--dependabot --deny '**/flake.lock'`; note that `'**/flake.lock'` also holds root `flake.lock` unlike `sh/gh/dependabot.py`) and has landed a non-denied canary Dependabot PR without `.github/workflows/dependabot.yml`. Verify from the watcher logs or a Dependabot PR landed by `quest-land` without `Request landing` requesting it.

## Closes

- [#14355](https://github.com/moq-dev/moq/issues/14355)

## Related

- [Scope quest.toml [land.generated] to standalone_locks failures](/quest/0.22.0/ci-scope-land-generated-units.md) - sibling CI quest from [#14355](https://github.com/moq-dev/moq/issues/14355)
