# [M] Move nightly report history off gh-pages into Backblaze B2

## Goal

Move nightly benchmark, relay, interop, and interop-runner report history off the `gh-pages` branch into Backblaze B2 with a compact commit-SHA benchmark format and store each writer's latest rendered Pages subdirectory in B2 so any single writer assembles and deploys the full GitHub Pages tree cleanly, then delete `gh-pages` after verified cutover without changing published GitHub Pages URLs or report semantics.

## Plan

Imported 2026-12-07 from [moq-dev/moq#11066](https://github.com/moq-dev/moq/issues/11066). Placed in `0.22.x-later` as Wave 2 CI/repo hygiene.

Decided 2026-12-07 (maintainer, `/quest-import` of [#11066](https://github.com/moq-dev/moq/issues/11066)):
- ✅ Use Backblaze B2 (matching `mbx` and `nix.moq.dev`'s B2 startup credits) and store each writer's latest rendered HTML/logs subdirectory in B2 alongside compact raw history so any single writer assembles and deploys the full 4-subdirectory Pages tree (rejected: Cloudflare R2; re-rendering all 4 subdirectories from raw history on every single deploy).

Verified state on `main`:
- All 4 `gh-pages` writers deploy via `actions/upload-pages-artifact` + `sh/gh/pages-deploy.sh` (GitHub Pages never builds from `gh-pages`), serialized by `concurrency: group: benchmark-pages`:
  1. `.github/workflows/nightly.yml:342-418` (`benchmark-site`: `sh/gh/bench-publish.sh` + `github-action-benchmark` + `sh/gh/bench-report.py`).
  2. `.github/workflows/smoke.yml:390-440` (`relays-report` -> `sh/gh/pages-publish.sh relays`).
  3. `.github/workflows/smoke.yml:584-633` (`interop-runner-report` -> `sh/gh/pages-publish.sh interop-runner`).
  4. `.github/workflows/interop.yml:241-289` (`report` -> `sh/gh/pages-publish.sh interop`).
- `sh/gh/bench-report.py:379-425` reads only `commit.id`, `commit.timestamp`, `run.date`, `bench.name`, `bench.unit`, and `bench.value` from `data.js`; full `github-action-benchmark` commit payloads are dead weight.
- `bench/README.md:917-923, 959-968` and `quest/m4/bench-sources.md:27-29` currently reference `gh-pages` for local table rendering.

Implementation guidance:
- Sequence after [moq-dev/moq#9854](https://github.com/moq-dev/moq/pull/9854) (`bench/swole-harness`), which heavily edits `sh/gh/bench-report.py`, `sh/gh/bench-publish.sh`, `.github/workflows/nightly.yml`, and `bench/README.md`.
- Provision/wire the Backblaze B2 bucket (with public read for `bench/README.md` local rendering and `smoke.yml` history reads, and write credentials in the `github-pages` environment).
- Migrate existing `gh-pages` histories (`bench/`, `relays/`, `interop/`, `interop-runner/`) into the B2 bucket in the compact format, update all 4 writers + `sh/gh/pages-publish.sh` + `bench/README.md` + `quest/m4/bench-sources.md` to read/write B2 and assemble the 4 rendered subdirectories for `actions/upload-pages-artifact`, verify a full Pages deploy for each writer, and delete the `gh-pages` branch once verified.

Public API: none. Wire: none.

## Waiting

- moq-dev/moq: [moq-dev/moq#9854](https://github.com/moq-dev/moq/pull/9854) (`bench/swole-harness`) merges to `main` so benchmark publishing scripts do not collide. Check with `gh pr view 9854 -R moq-dev/moq --json state` (`MERGED`).

## Closes

- [#11066](https://github.com/moq-dev/moq/issues/11066)
