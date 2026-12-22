# [XS] Delete the gh-pages branch

## Goal

The remote `gh-pages` branch is gone, with published GitHub Pages URLs and report semantics unchanged. Every Pages writer already stores its report in the `pages-moq-dev` bucket and deploys the site from it, and the shim that seeded the bucket from the branch is deleted.

## Plan

Imported 2026-12-07 from [moq-dev/moq#11066](https://github.com/moq-dev/moq/issues/11066). The move landed in [moq-dev/moq#11479](https://github.com/moq-dev/moq/pull/11479).

Verified 2026-12-21 against `gh-pages` at `eda9d78b99cc8b0beddee8340d9c2ebdc7b89d63`, the commit the bucket's `migrated` marker names:

- All 165,089 benchmark points and 57 commits on the branch are in the bucket's `bench/history.json` with the same units and values, and no older version of the branch's `data.js` files held a run its head lacks.
- The relay history matches for every run still inside its 60-run window. The older runs aged out as designed.
- The other files are each writer's latest render, which later runs replaced. Superseded renders and logs exist only in the branch's git history and its backup.

The whole branch history (420 commits) is backed up as a git bundle on `azure-arm`, at `/home/kixelated/backups/moq-gh-pages/gh-pages-eda9d78b99.bundle` (SHA-256 `20574d96c6aceb54c6c2557f007baf95ca13fd143416c7eb2393da9a8253a3a6`). To restore it, run `git fetch <bundle> refs/tmp/gh-pages-backup:refs/heads/gh-pages`, then push that branch.

Once the branch is deleted, delete this quest.

Public API: none. Wire: none.

## Waiting

- Maintainer (action): delete the branch, which the repository alone can't undo, with `git push --force-with-lease=gh-pages:eda9d78b99cc8b0beddee8340d9c2ebdc7b89d63 origin :gh-pages` (it refuses if the branch moved since the backup). Verify that `git ls-remote origin gh-pages` prints nothing and that `https://git.moq.dev/` still lists all 4 reports after the next Pages writer deploys.

## Closes

- [#11066](https://github.com/moq-dev/moq/issues/11066)
