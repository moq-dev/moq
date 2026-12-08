# [XS] Debounce cache.yml warm runs on main pushes

## Goal

Debounce `.github/workflows/cache.yml` on `main` pushes by adding path filtering for `warm` inputs and `concurrency` (`cancel-in-progress: true`) on the `warm` job so rapid `main` pushes stop burning GitHub-hosted macOS runner slots (5-job cap) and B2 cache traffic, without touching Dependabot `Cargo.nix` regeneration ([moq-dev/moq#11052](https://github.com/moq-dev/moq/pull/11052)) or `RELEASE.md`'s post-publish `phase = "additive"` rule.

## Plan

Imported 2026-12-07 from [moq-dev/moq#11079](https://github.com/moq-dev/moq/issues/11079) (narrowed to Part 1 only: Part 2 is already solved by 10/10 open PR [moq-dev/moq#11052](https://github.com/moq-dev/moq/pull/11052), and Part 3 contradicted `RELEASE.md:8` and `queue-build.yml:96-99`). Placed in `0.22.x-later` as Wave 2 CI cost/capacity hygiene.

Decided 2026-12-07 (maintainer, `/quest-import` of [#11079](https://github.com/moq-dev/moq/issues/11079)):
- ✅ Keep `push: [main]` with `paths:` filtering for `warm` inputs plus `concurrency: { group: cache-warm, cancel-in-progress: true }` on `warm` (rejected: replacing `push: [main]` with a periodic 1-2 hour schedule, which delays warming after `flake.lock` or `js/libav` updates).

Verified state on `main`:
- `.github/workflows/cache.yml:7-10, 22, 42` runs exclusively on GitHub-hosted runners (`ubuntu-24.04`, `ubuntu-24.04-arm`, `macos-latest`), not self-hosted runners.
- Only `runtime` (lines 47-49) has a `concurrency:` block (`cache-runtime`); `warm` has none, so rapid `main` pushes queue redundant 3-platform matrices that contend on the 5-concurrent hosted macOS limit.

Implementation guidance:
- Add `concurrency: { group: cache-warm-${{ matrix.os }}, cancel-in-progress: true }` (or per-workflow/job group) on `warm` so newer `main` pushes cancel stale in-flight `warm` runs without cancelling `runtime` (or split `warm` path-gating via a lightweight change-detection job so `warm` runs only when Nix/flake/devshell/`js/libav` inputs change, while `runtime` runs when `rs/` / workspace files change).
- Preserve `workflow_dispatch` so both jobs can always be warmed manually.

Public API: none. Wire: none.

## Closes

- [#11079](https://github.com/moq-dev/moq/issues/11079)
