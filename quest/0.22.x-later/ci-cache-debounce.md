# [XS] Debounce cache.yml warm runs on main pushes

## Goal

Debounce `.github/workflows/cache.yml` on `main` pushes by adding per-runner `concurrency` on the `warm` job and per-job path gating for `warm` inputs (without skipping `runtime` on Rust pushes or letting warm-only runs qualify as `just gh cache-rev` Smoke pins) so rapid `main` pushes stop burning GitHub-hosted macOS runner slots (5-job cap) and B2 cache traffic, without touching Dependabot `Cargo.nix` regeneration ([moq-dev/moq#11052](https://github.com/moq-dev/moq/pull/11052)) or `RELEASE.md`'s post-publish `phase = "additive"` rule.

## Plan

Imported 2026-12-07 from [moq-dev/moq#11079](https://github.com/moq-dev/moq/issues/11079) (narrowed to Part 1 only: Part 2 is already solved by 10/10 open PR [moq-dev/moq#11052](https://github.com/moq-dev/moq/pull/11052), and Part 3 contradicted `RELEASE.md:8` and `queue-build.yml:96-99`). Placed in `0.22.x-later` as Wave 2 CI cost/capacity hygiene.

Decided 2026-12-07 (maintainer, `/quest-import` of [#11079](https://github.com/moq-dev/moq/issues/11079)):
- ✅ Keep `push: [main]` with path-filtered `warm` gating plus per-runner concurrency on `warm` (rejected: replacing `push: [main]` with a periodic 1-2 hour schedule, which delays warming after `flake.lock` or `js/libav` updates).

Verified state on `main`:
- `.github/workflows/cache.yml:7-10, 16, 22, 42` runs exclusively on GitHub-hosted runners (`matrix.runner: [ubuntu-24.04, ubuntu-24.04-arm, macos-latest]`), not self-hosted runners.
- Only `runtime` (lines 45-49) has a `concurrency:` block (`group: cache-runtime-${{ github.ref }}`, `cancel-in-progress: false`, explicitly documented so busy `main` pushes drop pending duplicate runs without starving active cold dependency uploads); `warm` has none, so rapid `main` pushes queue redundant 3-platform matrices that contend on the 5-concurrent hosted macOS limit.
- `.github/justfile:12-21` (`just gh cache-rev`, used by `.github/workflows/smoke.yml:218`) picks the newest `cache.yml` push run with workflow-level `--status success` assuming its `runtime` closures were published.

Implementation guidance:
- Add per-runner concurrency on `warm` keyed on `${{ matrix.runner }}` (matching `.github/workflows/cache.yml:22`, NOT `matrix.os`):
  `concurrency: { group: cache-warm-${{ matrix.runner }}-${{ github.ref }}, cancel-in-progress: false }`.
  Using `cancel-in-progress: false` (matching `runtime` at lines 45-49) collapses queued duplicate pushes to one pending run per runner without starving 60-minute cold macOS uploads on busy `main`.
- Gate `warm` by path via per-job change detection rather than a workflow-level `on.push.paths:` filter (a workflow-level `paths:` filter limited to `warm` inputs would also skip `runtime` on Rust-only pushes). Keep `runtime` running on `main` pushes (or if `runtime` is also path-gated, update `just gh cache-rev` in `.github/justfile` to require a `runtime` job with `conclusion == "success"` so a warm-only run never qualifies as a Smoke pin).
- Preserve `workflow_dispatch` so both `warm` and `runtime` can always be run manually.

Public API: none. Wire: none.

## Closes

- [#11079](https://github.com/moq-dev/moq/issues/11079)
