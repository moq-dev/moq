# [S] Move Interop's interop job to public-async runners

## Goal

Route `.github/workflows/interop.yml`'s `interop` job onto the self-hosted `public-async` shared-cache runners on `moq-dev/moq` `main`, keeping `wire-compat`, `report`, and `publish` on GitHub-hosted runners, and verify the first `public-async` run step-by-step against recent hosted runs.

## Plan

Decided 2026-12-25 (maintainer): ✅ allow Interop's `interop` job onto the `public-async` shared-cache runners now that https://github.com/moq-dev/moq/pull/13872 split `wire-compat` into its own hosted job, confirming the trust-boundary widening (rejected: keeping `interop` on GitHub-hosted runners and closing).

On `main`, `wire-compat` already runs in its own hosted job (consuming the `wire-compat-binaries` artifact built by `interop`), so `interop` runs only this tree and lockfile-pinned dependencies. `sh/gh/workflow-security.test.ts` (which replaced `sh/gh/queue.test.ts` in https://github.com/moq-dev/moq/pull/13875) automatically scans every workflow job referencing `public-async` and enforces the `runs-on` guard, empty `environment`, no `secrets`, and no non-`id-token` write permissions.

1. **Route `interop` (`/.github/workflows/interop.yml`)**: after the allowlist `Waiting` item is done, change only the `interop` job's `runs-on` to match sibling `public-async` workflows (such as `.github/workflows/video.yml`):
   ```yaml
   runs-on: ${{ github.ref == 'refs/heads/main' && github.repository == 'moq-dev/moq' && fromJSON('["self-hosted","public-async"]') || 'ubuntu-latest' }}
   ```
   Keep `wire-compat`, `report`, and `publish` on `ubuntu-latest`, and remove any outdated hosted-only comments if present.
2. **Alerts and security tests**:
   - Add `"Interop"` to the cancelled-schedule `public-async` alert list in `.github/workflows/alert.yml` and `routed` in `sh/gh/alert.test.ts`, so a scheduled run that sits queued on `public-async` until the next night's run cancels it alerts Discord.
   - Verify `sh/gh/workflow-security.test.ts` covers `interop.yml:interop` (and update it if any explicit allowlist/guard check needs adjustment), then run `just gh check`.
3. **Post-land verification**: inspect the first `public-async` Interop run on `main` and compare it step-by-step against recent hosted runs (about 85 minutes hosted on 2026-12-24):
   - confirm the `wire-compat-binaries` artifact uploaded from `public-async` runs cleanly on the hosted `wire-compat` runner;
   - compare every step's pass/fail status and duration against recent hosted runs, paying close attention to real-time media and `stream-credit` steps under `public-async`'s low CPU priority and distinguishing pre-existing red steps from new regressions.

## Waiting

- Maintainer (action): add `.github/workflows/interop.yml` to the `public-async` runner group allowlist (in both runner-group configuration and the live GitHub runner group), and verify `.github/workflows/interop.yml` appears in the runner group's allowed workflows before routing `interop` to `public-async`.

## Closes

- [#13883](https://github.com/moq-dev/moq/issues/13883)

## Related

- [Verify the first public-async runs of the moved x86 Linux CI jobs](/quest/0.22.0/ci-public-async-runners.md) - sibling `public-async` runner rollout and alert/guard pattern
