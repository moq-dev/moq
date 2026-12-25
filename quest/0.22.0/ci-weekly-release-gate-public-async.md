# [S] Run Weekly release Gate on public-async runners for main

## Goal

Weekly release's x86-64 `Gate` job (`.github/workflows/weekly-release.yml:49-53`) runs on the self-hosted `public-async` runners for `refs/heads/main` (while falling back to `ubuntu-24.04` on other refs such as cut branches), eliminating hosted-runner disk exhaustion on `main` without splitting `Gate` into two hosted jobs.

Non-goals: hosted-runner disk cleanup for cut branches (shipped separately in `.github/workflows/weekly-release.yml`); changing `Gate`'s check scope or permissions.

## Plan

Decided 2026-12-25 (maintainer): ✅ ship hosted disk cleanup in `.github/workflows/weekly-release.yml` separately for cut branches, and move `refs/heads/main` `Gate` runs to `public-async` runners in this quest after `moq/.github/workflows/weekly-release.yml@refs/heads/main` is added to the `public-async` runner-group allowlist (rejected: splitting `Gate` into two hosted jobs that build the workspace twice).

1. Once `moq/.github/workflows/weekly-release.yml@refs/heads/main` is admitted to the `public-async` runner-group allowlist (see `## Waiting`), update `jobs.gate.runs-on` in `.github/workflows/weekly-release.yml:52` to use the exact `public-async` guard enforced by `sh/gh/workflow-security.test.ts:173-186` and used by `.github/workflows/suite-tests.yml:19,143`:
   `runs-on: ${{ github.ref == 'refs/heads/main' && github.repository == 'moq-dev/moq' && fromJSON('["self-hosted","public-async"]') || 'ubuntu-24.04' }}`
2. Update the comment above `jobs.gate` (`.github/workflows/weekly-release.yml:44-48`) to reflect that `main` runs on `public-async` while cut/other branches fall back to hosted `ubuntu-24.04`.
3. Verify `.github/workflows/alert.yml:74-83` and `sh/gh/alert.test.ts:38,247-257`: `Weekly release` is already in `alert.yml:82`'s cancelled-schedule `public-async` alert list, so confirm `just gh check` and `sh/gh/workflow-security.test.ts` pass with no secrets or non-`id-token` write permissions on `gate`.
4. After merging, verify the next scheduled or dispatched `Weekly release` run on `main` executes `Gate` on a `public-async` runner without disk exhaustion.

Public API: none. Wire: none.

## Waiting

- Maintainer (action): add `moq/.github/workflows/weekly-release.yml@refs/heads/main` to the `public-async` runner-group allowlist, and confirm a dispatched `Weekly release` `Gate` job on `main` is picked up rather than left queued.

## Closes

- [#14063](https://github.com/moq-dev/moq/issues/14063)

## Related

- [Verify the first public-async runs of the moved x86 Linux CI jobs](/quest/0.22.0/ci-public-async-runners.md) - tracks the other workflows routed to `public-async` runners
