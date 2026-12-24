# [S] Retire alert.yml and Discord workflow alerting

## Goal

Remove `.github/workflows/alert.yml`, `sh/gh/alert.sh`, `sh/gh/alert.ts`, `sh/gh/alert.test.ts`, the `just gh alert` recipe in `.github/justfile`, and the `alert` GitHub Environment (`DISCORD_WEBHOOK` secret) once `kixel.quest` monitors every run category `alert.yml` covers today: scheduled cron workflows (`GStreamer CI image`, `Instructions`, `Interop`, `Nightly`, `Smoke`, `Smoke toolchain update`, `TS`, `Video`) plus release and publishing workflows across all non-PR triggers (including `workflow_run` on `release-brew`, `workflow_dispatch` on `apt-repo`, `rpm-repo`, and `release-winget`, and `cancelled` conclusions for any cause on the queued publishers `apt-repo`, `Release FFI`, `Release Go`, `Release Swift Lib` (except manual dry runs), `Release Kotlin FFI`, `Release Kotlin lib`, `release-brew`, and `rpm-repo`).

Non-goals: changing which scheduled or release workflows exist, or modifying `kixel.quest` itself.

## Plan

Decided 2026-11-30 (maintainer, `/quest-plan` in `kixel-ai/quest`, [kixel-ai/quest#1080](https://github.com/kixel-ai/quest/pull/1080)):

- ✅ Detect failed non-PR GitHub runs directly inside `kixel.quest` across every installed repository instead of maintaining per-repo `alert.yml` workflows and `DISCORD_WEBHOOK` secrets (rejected: per-repo `POST /alerts` workflow steps; waiting for `quest.toml` coalesced nightlies).

Implementation notes:

- Before deleting, verify `kixel.quest` covers every alert category `.github/workflows/alert.yml` enforces on `moq-dev/moq` (never treating a single passing Nightly check as sufficient):
  - Opens an incident at `https://kixel.quest/a/<id>` (and forwards to Discord/Web Push) for `failure` and `timed_out` on scheduled cron workflows (`GStreamer CI image`, `Instructions`, `Interop`, `Nightly`, `Smoke`, `Smoke toolchain update`, `TS`, `Video`) and on release/publishing workflows across all non-PR triggers (`push` on `Release *`, `workflow_dispatch` on `apt-repo`, `rpm-repo`, `release-winget`, and `Release *`, and chained `workflow_run` on `release-brew`), and auto-resolves on recovery.
  - Opens an incident for the `cancelled` conclusion (regardless of cause, manual cancel or full queue) on the queued publishers in `.github/workflows/alert.yml`: `apt-repo`, `Release FFI`, `Release Go`, `Release Swift Lib` (except manual dry runs), `Release Kotlin FFI`, `Release Kotlin lib`, `release-brew`, and `rpm-repo`.
  - Keep `.github/workflows/alert.yml` active for any publishing trigger or cancelled-publisher rule that the deployed `kixel.quest` detector does not yet cover; only delete `alert.yml` once `kixel.quest` is verified on scheduled runs, publishing triggers, and cancelled publishes.
- Delete `.github/workflows/alert.yml`, `sh/gh/alert.sh`, `sh/gh/alert.ts`, and `sh/gh/alert.test.ts`.
- Remove the `alert` recipe from `.github/justfile`, any `alert.sh check-coverage` / `alert.test.ts` call from `just gh check` / `just gh test` / `sh/dispatch.sh`, and the `alert` environment row from `infra/README.md`.
- Update stale `alert.yml` mentions in open quests ([the recurring cost audit](/quest/0.24/audit-cost.md), `quest/0.24/workflow-audit-followups.md`) to point to `kixel.quest` alert monitoring.
- Delete the unused `alert` GitHub Environment (and its `DISCORD_WEBHOOK` secret) on `moq-dev/moq` once merged.

Tests: `just ci` passes with `alert.yml`, `sh/gh/alert.sh`, `sh/gh/alert.ts`, and `sh/gh/alert.test.ts` removed and no remaining references in workflows, scripts, or docs.

## Waiting

- kixel-ai/quest: [CI-run alert detection](https://github.com/kixel-ai/quest/blob/main/quest/m0/alerts/ci-runs.md) and [alert visibility and Discord forwarding](https://github.com/kixel-ai/quest/blob/main/quest/m0/alerts/visibility.md) land and are deployed on `kixel.quest`, verified on `moq-dev/moq` for scheduled crons, publishing triggers (`workflow_run` on `release-brew`, `workflow_dispatch` on `apt-repo`/`rpm-repo`/`release-winget`, `push` on `Release *`), and `cancelled` runs of `apt-repo`, `Release FFI`, `Release Go`, `Release Swift Lib` (except manual dry runs), `Release Kotlin FFI`, `Release Kotlin lib`, `release-brew`, and `rpm-repo`. Check both quest files are deleted from `kixel-ai/quest`'s `main`.
