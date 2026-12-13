# [S] Delete gh-pages after the Pages bucket cutover

## Goal

Once every nightly Pages writer has published from the `pages-moq-dev` Backblaze B2 bucket, the `gh-pages` branch and the one-time migration shim that seeded the bucket from it are deleted, without changing published GitHub Pages URLs or report semantics.

## Plan

Imported 2026-12-07 from [moq-dev/moq#11066](https://github.com/moq-dev/moq/issues/11066). The move itself landed in [moq-dev/moq#11479](https://github.com/moq-dev/moq/pull/11479): the 4 writers (`nightly.yml` `benchmark-site`, `smoke.yml` `relays-report` and `interop-runner-report`, `interop.yml` `report`) store their rendered directory in the bucket and assemble the whole site from it (`sh/gh/pages-publish.sh`), and the benchmark history is the compact `bench/history.json` (`sh/gh/bench-report.py` `record`). The first writer to run on `main` after that merge seeds the bucket from `gh-pages` through `sh/gh/pages-migrate.sh` and writes the bucket's `migrated` marker naming the `gh-pages` commit it copied.

Steps:

1. Confirm the cutover: `curl -fsS https://f005.backblazeb2.com/file/pages-moq-dev/migrated` names `gh-pages`' head (`git ls-remote origin gh-pages`), and each of the 4 writer jobs has succeeded at least once since (`gh run list --workflow <file> --branch main`, then the job's conclusion). After a relay or interop deploy, `https://git.moq.dev/` still lists all 4 reports and `https://git.moq.dev/bench/` shows the table with tonight's commit. If the marker names an older `gh-pages` commit, an old-code writer queued before the merge pushed there after the seed: copy that writer's directory from `gh-pages` into the bucket's `site/<directory>/` (`rclone sync`, as `sh/gh/pages-migrate.sh` does) and re-run any writer to deploy it. If that writer was Nightly's, also add the commits its `data.js` has that `bench/history.json` lacks (`bench-report.py migrate` converts it; store the missing commits into the bucket's history) before re-running Nightly's site job. Never re-seed the whole bucket, which would drop benchmark points recorded since.
2. In one PR: delete `sh/gh/pages-migrate.sh` and its calls in `sh/gh/pages-publish.sh` and `sh/gh/bench-publish.sh`; delete `migrate`, `MOVED`, `renamed`, and `DATA_PREFIX` from `sh/gh/bench-report.py` with its `migrate` subcommand; and in `sh/gh/bench-report.test.py` delete the migration test and `data_js`, keeping the writers test by pre-populating its local bucket (`migrated`, `bench/history.json`, `site/`) instead of seeding it from a `gh-pages` fixture.
3. After that PR merges, delete the branch: `git push origin --delete gh-pages`. This is the irreversible step; the bucket's `site/` and `bench/history.json` hold everything the site needs, and B2 keeps any overwritten version for 30 days.

Public API: none. Wire: none.

## Waiting

- moq-dev/moq: the first `main` run of each Pages writer after [moq-dev/moq#11479](https://github.com/moq-dev/moq/pull/11479) merges seeds the bucket and publishes; check it with step 1.

## Closes

- [#11066](https://github.com/moq-dev/moq/issues/11066)
