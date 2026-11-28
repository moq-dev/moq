# [S] Remove checks: write from self-hosted queue reporting and drop gh-readonly-queue from cache-write

## Goal

The `main` merge queue requires the native `Queue build / Build` check directly (with `.github/workflows/queue-pr.yml` posting a skipped `Queue build / Build` on PR heads for queue admission, and deleting the self-hosted `report` job and all `checks: write` permissions from `queue.yml` and `queue-build.yml`), and the `cache-write` GitHub Environment no longer admits `gh-readonly-queue/main/*` deployment refs.

## Plan

Decided 2026-11-28 (maintainer, `/quest-plan` of the pre-0.22 design-gate audit): ✅ switch ruleset 2420853 from `Queue` to `Queue build / Build` (deleting `report` and `checks: write`, overriding the earlier `--accept` on [moq-dev/moq#9659](https://github.com/moq-dev/moq/pull/9659) and [moq-dev/moq#9660](https://github.com/moq-dev/moq/pull/9660); rejected: moving `report` to `ubuntu-latest`; keeping self-hosted `report` with `$HOME` isolation), and remove the stale `gh-readonly-queue/main/*` policy from `cache-write` ([moq-dev/moq#9605](https://github.com/moq-dev/moq/pull/9605)).

Caused by [moq-dev/moq#9659](https://github.com/moq-dev/moq/pull/9659), [moq-dev/moq#9660](https://github.com/moq-dev/moq/pull/9660), and [moq-dev/moq#9605](https://github.com/moq-dev/moq/pull/9605).

Today `.github/workflows/queue-build.yml:82-102` runs bare `gh api` with `permissions: checks: write` on the same persistent `[self-hosted, moq-queue]` runner and writable `$HOME` where `build` executes candidate PR code (including auto-enqueued Dependabot PRs via `.github/workflows/dependabot.yml:29-81`), with no retry on 5xx. Meanwhile `cache-write` holds `NIX_SIGNING_KEY` and release B2 keys (`infra/README.md:236-237,334-339`), yet `infra/README.md:64` still documents a live `gh-readonly-queue/main/*` deployment branch policy.

Stage the queue migration in order so PR admission never stalls (GitHub requires a PR's required checks to pass or skip on the PR head before admitting it to the queue, and `Queue build / Build` only runs on `merge_group` unless staged on PR heads too). Stage 1, [moq-dev/moq#9880](https://github.com/moq-dev/moq/pull/9880), added a `queue-build` job (`Queue build / Build`) to `.github/workflows/queue-pr.yml` beside the `Queue` job: both skip on a PR and each posts its skipped context on a dispatched open main PR head. The rest:

1. **Backfill existing open PR heads:** once Stage 1 is on `main`, dispatch `gh workflow run queue-pr.yml -f sha=<head>` for each open PR into `main` whose head lacks a `Queue build / Build` check run, then verify every open main PR head reports it (`gh api repos/moq-dev/moq/commits/<head>/check-runs --jq '.check_runs[].name'`), so no open PR head is blocked from entering the queue when the ruleset switches. A PR whose head moves after Stage 1 lands gets the context from its own `pull_request` run.
2. **Maintainer admin steps (listed under `## Waiting` below):** switch ruleset 2420853 from `Queue` to `Queue build / Build` (moq-dev/moq's main ruleset is not in `kixel-ai/dotfiles` `bin/repo-settings`, so the switch is per repository), and delete `gh-readonly-queue/main/*` from `cache-write`'s deployment branch policies.
3. **Stage 2 PR (after the ruleset switch):** delete the `report` job and all `checks: write` permissions from `.github/workflows/queue.yml` (the `build` call's `permissions`) and `.github/workflows/queue-build.yml` (the `report` job and the header comment about it), delete the `queue` (`Queue`) job from `.github/workflows/queue-pr.yml` and its transition comment, update `sh/gh/queue.test.ts` accordingly (dropping the `report` stub test, still preserving the open-PR-head dispatch check), and update `CONTRIBUTING.md`'s landing gate and `infra/README.md`'s `cache-write` row.

Verification: confirm via `gh api` that ruleset 2420853 requires `Queue build / Build` and `cache-write`'s deployment branch policies list only `main` and the five release tag patterns, and confirm Stage 2 lands cleanly through the merge queue.

Public API: none. Wire: none.

## Waiting

- Maintainer (action): once Stage 1 ([moq-dev/moq#9880](https://github.com/moq-dev/moq/pull/9880)) has landed on `main` and existing open PR heads have been backfilled and verified to carry `Queue build / Build` via `queue-pr.yml` dispatch, switch moq-dev/moq ruleset 2420853 from required check `Queue` to `Queue build / Build`, keeping integration 15368 (GitHub Actions). An agent token lacks repo-admin rights to edit rulesets. Done when `gh api repos/moq-dev/moq/rulesets/2420853 --jq '.rules[] | select(.type == "required_status_checks") | .parameters.required_status_checks[].context'` prints `Queue build / Build` and not `Queue`.
- Maintainer (action): delete the `gh-readonly-queue/main/*` deployment branch policy from the `cache-write` GitHub Environment. An agent token lacks repo-admin rights to edit environment deployment policies. Done when `gh api repos/moq-dev/moq/environments/cache-write/deployment-branch-policies --jq '.branch_policies[].name'` does not list `gh-readonly-queue/main/*`.
