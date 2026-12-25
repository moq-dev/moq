# [M] Land release through Kixel Quest's guarded candidate instead of GitHub's merge queue

## Goal

Land `release` PRs through Kixel Quest's guarded candidate (`refs/heads/quest-queue/release/candidate`) on the x86-64 `[self-hosted, public]` runners with `Merge queue / CI` reported on the candidate, keeping merge commits, and remove `merge_group` triggers and branches from all workflows and `rust-cache`.

## Plan

Decided 2026-12-25 (maintainer): ✅ move `release` landings from GitHub's merge queue to Kixel Quest's guarded candidate (`quest-queue/release/candidate`) in `0.22.0`, after pending `release` backports land (update the `Queue candidate` ruleset first, then land the expand-phase workflow changes on `main` and port the `release`-side files, prove one clean `release` landing from the candidate, and only then remove `merge_group`; rejected: keeping `release` on GitHub's native merge queue).
Decided 2026-12-25 (maintainer): ✅ mirror/extend the separate `Quest land` ruleset (`29586158`) for `release` for `pull_request` enforcement while keeping `required_status_checks` in `release` ruleset (`24392632`) without `moq-bot` in `24392632`'s `bypass_actors`, so `required_status_checks` stays binding on `moq-bot` (Integration `1039466`) while allowing `moq-bot` to push tested guarded candidates (rejected: adding `moq-bot` as a bypass actor on `release` ruleset `24392632`).

Verified state on `main` and `release`:
- `Queue candidate` ruleset (`29382967`) currently protects only `refs/heads/quest-queue/main/candidate`.
- `release` ruleset (`24392632`) currently enforces `deletion`, `non_fast_forward`, `required_status_checks`, `pull_request`, and `merge_queue` without `moq-bot` (Integration `1039466`) in `bypass_actors`; `Quest land` ruleset (`29586158`) currently targets `~DEFAULT_BRANCH` with `moq-bot` in `bypass_actors`.
- Open PRs against `release`: only release-plz PR https://github.com/moq-dev/moq/pull/14040 (no pending backports).
- The x86-64 `[self-hosted, public]` runners already admit pushes to `refs/heads/quest-queue/release/candidate`.

Steps (expand before contract):

1. **Expand workflows on `main`**:
   - `.github/workflows/queue.yml`: add `quest-queue/release/candidate` to `on.push.branches` alongside `quest-queue/main/candidate` (keep `merge_group` during expand).
   - `.github/workflows/queue-build.yml`:
     - Admit `github.ref == 'refs/heads/quest-queue/release/candidate'` on non-deleted `push` in `jobs.build.if`.
     - Route `refs/heads/quest-queue/release/candidate` to `[self-hosted, public]` with `timeout-minutes: 170` (matching `release` `merge_group`).
     - Update `Verify candidate ref` to accept exact case-sensitive `'refs/heads/quest-queue/main/candidate'` or `'refs/heads/quest-queue/release/candidate'`.
     - Update `Resolve base` so a `push` to `refs/heads/quest-queue/release/candidate` resolves `git merge-base refs/remotes/origin/release HEAD` (fetching `origin/release` if absent), while keeping `refs/remotes/origin/main` available for `API diff`'s `HEAD^2` ancestor check.
     - Run `Gate`, `Isolated features`, and `API diff` (and skip `Check`) for `refs/heads/quest-queue/release/candidate` just as for `release` `merge_group`.
   - `.github/actions/rust-cache/action.yml`: admit `Queue` on `refs/heads/quest-queue/release/candidate` in both the expression guard (`Require a reviewed tree on self-hosted runners`) and the exact case-sensitive bash check (`Require the exact ref on self-hosted runners`).
   - `sh/gh/workflow-security.test.ts` and `sh/gh/alert.test.ts`: extend candidate ref security and alert tests to cover `refs/heads/quest-queue/release/candidate`. Run `just gh check`.
2. **Port expand changes to `release`**:
   - Port `.github/workflows/queue.yml` and `.github/actions/rust-cache/action.yml` candidate additions onto `release` (since a `push` to `quest-queue/release/candidate` runs `queue.yml` and `./.github/actions/rust-cache` from `release`'s tree), and update `release`'s older tests (`sh/gh/queue.test.ts`, which pins `push.branches` to `["quest-queue/main/candidate"]`, and `sh/gh/setup.test.ts`, which asserts `quest-queue/release/candidate` is refused) so the port passes `release`'s own `just gate`.
3. **Switch `release` ruleset + queue watcher and prove one clean landing**:
   - Before or together with dropping `merge_queue` from `release`'s ruleset (`24392632`), remove `.github/workflows/queue-pr.yml`'s `pull_request: branches: [release]` stub on `release` (dispatching `gh workflow run queue-pr.yml -f sha=<head>` from `main` for the stub-removal PR itself while `merge_queue` still requires `Merge queue / CI`, keeping `main`'s `workflow_dispatch` arm until the removal PR lands, then removing the `release` arm of `workflow_dispatch` or deleting `queue-pr.yml` once nothing uses it and updating `sh/gh/workflow-security.test.ts`), and confirm no open `release` PR head still carries a retained skipped `Merge queue / CI` check (superseding any with a new head commit) so a skipped check can never satisfy `required_status_checks` on an untested `release` PR.
   - Keep `required_status_checks` in `release` ruleset (`24392632`) without adding `moq-bot` to `24392632`'s `bypass_actors`, drop `merge_queue` and move `pull_request` out of `24392632` into a separate ruleset mirroring/extending `Quest land` (`29586158`) for `release` (where `moq-bot`, Integration `1039466`, is a bypass actor), so `required_status_checks` stays binding on `moq-bot` while allowing `moq-bot` to push tested guarded candidates (rollback: re-enable `merge_queue`, restore both the `queue-pr.yml` stub and its `release` `workflow_dispatch` arm, and dispatch or push a new head on any PR opened while the stub was absent if the proof landing fails).
   - Point `release`'s Kixel Quest queue watcher at `quest-queue/release/candidate` (preserving merge commits) and verify one `release` PR lands cleanly with `Merge queue / CI` reported on the candidate.
4. **Contract (`merge_group` removal, `release` first then `main`)**:
   - First port the contract removal onto `release`: remove `on.merge_group` and `jobs.nvidia` (which calls `queue-nvidia.yml@main`) from `release`'s `.github/workflows/queue.yml`, remove `merge_group` / `gh-readonly-queue/*` from `release`'s `.github/actions/rust-cache/action.yml`, and update `release`'s `sh/gh/queue.test.ts` and `sh/gh/setup.test.ts`.
   - Only after `release`'s `queue.yml` no longer references `queue-nvidia.yml@main`, remove `merge_group` triggers, guards, and branches from `main`'s `.github/workflows/queue.yml` (including `jobs.nvidia`), `.github/workflows/queue-build.yml` (including `NVIDIA test scope`), `.github/workflows/queue-nvidia.yml` (`merge_group` arm only; keep its `workflow_call` path used by `quest/0.24/gpu-ci.md` and `quest/0.24/release-checks.md`), and `.github/actions/rust-cache/action.yml`.
   - Update `sh/gh/workflow-security.test.ts`, `sh/gh/alert.test.ts`, `RELEASE.md`, and `quest/0.24/release-checks.md` (retargeting its `release` candidate selection and `Release checks` evidence lookup from `merge_group` to `push` on `quest-queue/release/candidate`, plus `quest/0.24/gpu-ci.md`'s wording) to reflect guarded-candidate landings with no `merge_group` workflows remaining. Run `just gh check`.

## Waiting

- Maintainer (action): add `refs/heads/quest-queue/release/candidate` to the `Queue candidate` ruleset (`29382967`, matching `refs/heads/quest-queue/main/candidate` so only `moq-bot` and repository admins can create, update, or delete it) once any pending `release` PRs settle (currently only release-plz PR https://github.com/moq-dev/moq/pull/14040 is open on `release`); verify with `gh api repos/moq-dev/moq/rulesets/29382967 --jq '.conditions.ref_name.include'`.

## Closes

- [#13973](https://github.com/moq-dev/moq/issues/13973)
