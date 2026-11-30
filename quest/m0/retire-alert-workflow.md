# [S] Retire alert.yml and Discord workflow alerting

## Goal

Remove `.github/workflows/alert.yml`, `sh/gh/alert.sh`, `sh/gh/alert.test.ts`, the `just gh alert` recipe in `.github/justfile`, and the `alert` GitHub Environment (`DISCORD_WEBHOOK` secret) once `kixel.quest` monitors all scheduled, nightly, and release workflow runs directly from GitHub runs and routes their notifications.

Non-goals: changing which scheduled or release workflows exist, or modifying `kixel.quest` itself.

## Plan

Decided 2026-11-30 (maintainer, `/quest-plan` in `kixel-ai/quest`, [kixel-ai/quest#1080](https://github.com/kixel-ai/quest/pull/1080)):

- ✅ Detect failed scheduled, nightly, and release GitHub runs directly inside `kixel.quest` across every installed repository instead of maintaining per-repo `alert.yml` workflows and `DISCORD_WEBHOOK` secrets (rejected: per-repo `POST /alerts` workflow steps; waiting for `quest.toml` coalesced nightlies).

Implementation notes:

- Before deleting, verify `kixel.quest` opens an incident at `https://kixel.quest/a/<id>` (and forwards to Discord/Web Push) for a failing scheduled/release workflow on `moq-dev/moq` and auto-resolves it on recovery.
- Delete `.github/workflows/alert.yml`, `sh/gh/alert.sh`, and `sh/gh/alert.test.ts`.
- Remove the `alert` recipe from `.github/justfile`, any `alert.sh check-coverage` / `alert.test.ts` call from `just gh check` / `just gh test` / `sh/dispatch.sh`, and the `alert` environment row from `infra/README.md`.
- Update stale `alert.yml` mentions in open quests (`quest/m3/audit-cost.md`, `quest/m3/ffi-tag-queue.md`, `quest/m4/workflow-audit-followups.md`) to point to `kixel.quest` alert monitoring.
- Delete the unused `alert` GitHub Environment (and its `DISCORD_WEBHOOK` secret) on `moq-dev/moq` once merged.

Tests: `just ci` passes with `alert.yml`, `sh/gh/alert.sh`, and `sh/gh/alert.test.ts` removed and no remaining references in workflows, scripts, or docs.

## Waiting

- kixel-ai/quest: [CI-run alert detection](https://github.com/kixel-ai/quest/blob/main/quest/m0/alerts/ci-runs.md) and [alert visibility and Discord forwarding](https://github.com/kixel-ai/quest/blob/main/quest/m0/alerts/visibility.md) land and are deployed on `kixel.quest` covering `moq-dev/moq`. Check both quest files are deleted from `kixel-ai/quest`'s `main`.
