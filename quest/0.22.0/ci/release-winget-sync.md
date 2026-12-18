# [XS] Backfill WinGet manifests once WINGET_TOKEN can sync the fork

## Goal

The latest `moq-cli` and `moq-relay` releases reach `microsoft/winget-pkgs`, and the next tagged release submits both manifests hands-off.

## Plan

`release-winget.yml` now fast-forwards the token owner's `winget-pkgs` fork in its own step (`sh/gh/winget.sh sync`), failing before any write unless `WINGET_TOKEN` carries classic `public_repo` (or `repo`) and `workflow` scopes. Every submission since 2026-11-08 failed because `microsoft/winget-pkgs` changed its own workflow files and GitHub refuses to move a fork branch over those commits without `workflow` ([russellbanks/Komac#1726](https://github.com/russellbanks/Komac/issues/1726)); creating komac's PR branch in the fork hits the same check, so skipping the sync doesn't help.

As of 2026-12-16 `microsoft/winget-pkgs` holds `moq-dev.moq` 0.14.14 and `moq-dev.moq-relay` 0.17.14; every later release is missing. WinGet users install the newest version, so backfill only the newest release of each that has a Windows zip: `moq-cli-v0.22.3` and `moq-relay-v0.22.2` (branch dry runs resolved both; the later `moq-cli-v0.22.4` and `moq-relay-v0.22.3` have no Windows build, see [release-just-unzip-port](/quest/0.22.0/release-just-unzip-port.md)).

A dispatch on a tag runs that tag's own copy of the workflow, so the existing tags (`moq-cli-v0.22.3`, `moq-relay-v0.22.2`) backfill through their pre-sync-step workflow, where winget-releaser's `komac sync-fork` does the sync; the new sync step first runs on a tag cut after this lands on `release`. Once the token is rotated, dispatch `release-winget.yml` on those two tags, confirm the winget-pkgs PRs open, confirm the next new tag's "Sync the winget-pkgs fork" step passes, then delete this quest.

## Waiting

- Maintainer (action): Regenerate the classic PAT stored as `WINGET_TOKEN` in the `publish` Environment with scopes `public_repo` and `workflow` (the owner's `winget-pkgs` fork is 0 ahead, so the fast-forward discards nothing). Verify with `gh workflow run release-winget.yml --ref moq-cli-v0.22.3` and see "Submit to winget-pkgs" open a winget-pkgs PR.

## Closes

- [#12020](https://github.com/moq-dev/moq/issues/12020)
