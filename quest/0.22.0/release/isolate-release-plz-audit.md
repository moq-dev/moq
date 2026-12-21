# [S] Run release-plz patch audits in an isolated clone

## Goal

A repository command, covered by a linked-worktree test, runs `release-plz update` in an isolated clone free of dev-shell symlinks, prints proposed bumps, and leaves the caller's `HEAD`, index, and working tree untouched even on failure; `RELEASE.md` points at it.

## Plan

Imported 2026-12-20 from [#12677](https://github.com/moq-dev/moq/issues/12677).

Observed during the December additive cut (`6af8426c61`): `RELEASE.md` calls for running `release-plz update` in a scratch copy before choosing the candidate SHA, but in a linked Git worktree `release-plz 0.4.3`'s temporary directory still shares Git metadata with the caller's worktree, mutating the caller's `HEAD` and index (and leaving a detached checkout on lock conflict). Dev-shell symlinks into `/nix/store` also trigger a copy prefix error.

Steps:
- Add a repository command (e.g., a `just` recipe backed by a helper script under `sh/` alongside `sh/version.py`) that creates an independent local clone of the candidate revision with its own `.git` directory and no dev-shell `/nix/store` symlinks, runs `release-plz update` there, prints each proposed crate version bump, and cleans up on both success and failure.
- Add a linked-worktree test (wired into tooling checks alongside `sh/version.test.py`) verifying that both passing and failing runs leave the caller's `HEAD`, index, and working tree completely untouched.
- Update `RELEASE.md` (and `quest/0.22.0/release/cut.md` where it describes the dry-run step) to point at the new command.

Public API: none. Wire: none.

## Related

- [Cut an on-demand patch release](/quest/0.22.0/release/cut.md) - runs the additive patch audit before choosing a candidate SHA

## Closes

- [#12677](https://github.com/moq-dev/moq/issues/12677)
