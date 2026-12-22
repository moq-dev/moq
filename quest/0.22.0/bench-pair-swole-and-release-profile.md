# [S] Keep paired swole runs working across bumps and report relay instructions on cuts

## Goal

Weekly paired Rust benchmark runs continue comparing across `swole` version
bumps (or report clearly when a bump makes the base incompatible, while
preserving the fallback that times the head alone), and the release-cut
procedure includes a report-only `just bench-profile instructions` step against
the last release so multi-worker relay CPU regressions per frame are visible
before shipping.

Non-goals: adding a threshold or merge-queue gate for benchmarks (benchmarks
never gate the merge queue); adding the per-join benchmark sweep (owned by
`quest/0.22.x/join-wake.md` in
[moq-dev/moq#12980](https://github.com/moq-dev/moq/pull/12980)).

## Plan

Decided 2026-12-21 (maintainer, `/quest-import`,
[moq-dev/moq#12927](https://github.com/moq-dev/moq/issues/12927)):

- ✅ Keep paired benchmark runs comparing across `swole` version bumps (or
  report clearly when incompatible, preserving `sh/gh/nightly.sh`'s fallback
  that times the head alone when building the old side against the new `swole`
  fails).
- ✅ Add a report-only `just bench-profile instructions` step during release
  cuts with no threshold or gate (rejected: keeping it only in the periodic
  [performance audit](/quest/0.24/audit-perf.md); rejected: blocking releases
  on a benchmark threshold, since benchmarks never gate the merge queue).
- ✅ Leave the per-join benchmark sweep to `join-wake` in
  [moq-dev/moq#12980](https://github.com/moq-dev/moq/pull/12980).

Background and verified evidence:

- In the [2026-12-20 Weekly run](https://github.com/moq-dev/moq/actions/runs/50650828222),
  8 job logs failed paired Rust comparisons with `must come from the same
  release` because `swole` bumped between `BENCH_BASE` and `HEAD`.
  `sh/gh/nightly.sh` (around line 78, `swole()`) runs `nix run "$root#swole" --
  bench "$base" ...` and falls back to timing `HEAD` alone and recording
  `unpaired`, while `sh/gh/bench-report.py` (lines 461 and 570) requires 8
  points under one series name for trend flags and drops bases that timed
  nothing.
- `RELEASE.md` (around line 24) and the release cut quests
  ([on-demand cut](/quest/0.22.0/release/cut.md) and
  [cycle cut](/quest/0.24/cycle-cut.md)) currently leave multi-worker relay
  baselines to the periodic [performance audit](/quest/0.24/audit-perf.md),
  whose numbers live in [release-perf.md](/.github/release-perf.md).

Guidance:

- **Paired swole across bumps (`sh/gh/nightly.sh`, `bench/swole.sh`,
  `sh/gh/bench-report.py`)**: investigate whether `swole bench` can build the
  base side with the head's `swole` harness (or pass an override / patch) so
  paired comparisons keep working across `swole` version bumps. Where a base
  cannot build against the new `swole`, preserve `sh/gh/nightly.sh`'s fallback
  that times `HEAD` alone and make the report (`sh/gh/bench-report.py`) state
  clearly that the pair was skipped due to a `swole` version mismatch rather
  than silently showing an empty comparison. Test both the compatible-bump and
  fallback/incompatible paths.
- **Release-cut relay instructions step (`RELEASE.md`,
  `quest/0.22.0/release/cut.md`, `quest/0.24/cycle-cut.md`)**: add a
  report-only `just bench-profile instructions` comparison against
  `origin/release` (covering `chat` and `fanout` at multi-worker counts such as
  2 and 16 workers, matching the multi-worker contention signal in
  [release-perf.md](/.github/release-perf.md)) to the release-cut readiness
  checklist, explicitly noting it is report-only with no pass/fail threshold.
- **Related**: join-wake owns the per-join
  benchmark sweep.

Public API: none. Wire: none.

## Closes

- [#12927](https://github.com/moq-dev/moq/issues/12927)
