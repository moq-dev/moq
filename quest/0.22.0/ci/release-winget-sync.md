# [S] Restore WinGet fork sync and manifest submissions

## Goal

Tagged `moq-cli` and `moq-relay` releases reliably sync the `winget-pkgs` fork and submit WinGet manifests while reporting sync and submission failures separately and preserving read-only branch dry runs.

## Plan

Imported 2026-12-15 (found by [moq-dev/moq#11819](https://github.com/moq-dev/moq/pull/11819)). All 14 dispatches of `.github/workflows/release-winget.yml` failed: 1 resolving the fork owner and 13 inside `komac sync-fork` before submission (on Dec 14, the token owner's `winget-pkgs` fork `master` was 25,677 commits behind and 0 ahead of `microsoft/winget-pkgs`).

- Diagnose why `komac sync-fork` fails using GitHub's fork comparison and the upstream sync API's typed response.
- Restore safe fast-forward fork sync in `.github/workflows/release-winget.yml` (either updating `vedantmgoyal9/winget-releaser` / `komac` or syncing cleanly before submission) without discarding local fork commits or granting branch runs write access (`GITHUB_TOKEN` remains read-only on branch dry runs; `WINGET_TOKEN` stays scoped to the `publish` Environment on release tags).
- Report fork-sync failures separately from manifest-submission failures in `.github/workflows/release-winget.yml`, and add tooling tests in `sh/gh/` covering both failure paths and read-only branch dry runs.
- Verify a branch dry run resolves both Windows `.zip` assets, check which `moq-cli` / `moq-relay` releases are missing from `microsoft/winget-pkgs` before backfilling, and record a `Maintainer (action):` wait if rotating `WINGET_TOKEN` or performing a one-time manual reset of the token owner's fork is required.

Public API: none. Wire: none.

## Closes

- [#12020](https://github.com/moq-dev/moq/issues/12020)
