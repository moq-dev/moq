# [M] Nightly reruns only the benchmarks it is asked for

## Goal

`.github/workflows/nightly.yml` declares a `benchmarks` `workflow_dispatch` input (type `string`) and runs only the jobs that produce the named benchmarks, or everything when it is empty. A scheduled run, a dispatch without the input, and a dispatch with it empty are the Nightly they are today.

The consumer is Kixel Quest's regression bisect, which dispatches the Nightly on each step's commit and names the benchmarks still in question, one per line, as `metrics.json` names them (`BENCHMARKS` in [`src/regressions.ts`](https://github.com/kixel-ai/kixel.quest/blob/main/src/regressions.ts)). It reads the workflow file at that commit and sends the input only when it declares one of type `string`, so a Nightly without it is rerun whole, which is what the 12 bisect dispatches that prompted this did.

Non-goals: bisecting failed jobs (Kixel Quest dropped it) and the benchmarks' own timing or the paired comparison.

## Plan

Decided 2026-11-28 (maintainer, /quest-plan from kixel.quest's /quest-run): ✅ m3, since a named consumer waits on it: Kixel Quest's bisect (rejected: m4 as tooling nobody waits on; drop). Source: the follow-up of [kixel-ai/kixel.quest#254](https://github.com/kixel-ai/kixel.quest/pull/254) (planned in [#250](https://github.com/kixel-ai/kixel.quest/pull/250)), kept by the maintainer 2026-11-27 at its `/quest-merge` pick (✅ keep; rejected: drop):

> `nightly.yml` declares a `benchmarks` `workflow_dispatch` input (type string) and runs only the jobs that produce the named benchmarks, or everything when it's empty. Until then, moq's metric bisect steps still run the whole Nightly.

Guidance, for the implementer to confirm against the tree (the first review round, 2026-11-28, shaped it):

- Names are the series names `just gh benchmark-report nightly-metrics` writes to `kixel-metrics/metrics.json` ([`sh/gh/bench-report.py`](/sh/gh/bench-report.py)). The input holds them newline-separated, up to GitHub's 65,535 characters for all inputs together; Kixel Quest ends a bisect that would exceed it, so the workflow needs no length handling.
- Follow the [Instructions workflow](/.github/workflows/codspeed.yml), which already takes the same input: it writes the names to a file, passes `--allow-missing`, and names a benchmark its commit lacks in the job summary instead of failing, so Kixel Quest reads that suspect as skipped and still gets the rest (`bench/README.md`, "A step at a commit lacking some suspects"). Nightly does the same: skip names no job produces and report them in the summary. After the run, check the requested names against the head sample in `kixel-metrics` (the first in `metrics.json`, the dispatched commit's, which a bisect step reads; the paired bases' samples follow it) and fail when none was measured there, since a bisect would read a run that measured nothing as the regression gone; mapping alone cannot catch it, because any `size/` name, a typo included, maps to `sizes`.
- Selection is per matrix job of `nightly`: a job with `benchmark: true` runs when a named benchmark comes from its artifact group. Series are not prefixed with their source in `metrics.json`, and Criterion and nextest names carry runtime-formatted parameters, so do not parse the bench sources statically. Resolve names against the dispatched checkout with a mapping the tree already produces, such as each group's own listing (a per-recipe list of its benchmarks), since a bisect step's commit can predate or postdate renames; the names in the `bench-*` reports of the latest scheduled Nightly are hints only, never the source of truth. Keep one source of truth that [moq-dev/moq#9854](https://github.com/moq-dev/moq/pull/9854)'s renames reach.
- `size/<key>` series come from the `sizes` job, outside the matrix, which needs the release jobs it measures. A `size/` name runs `sizes` and those prerequisites; otherwise they skip with the rest of the workflow's non-benchmark jobs (audits, coverage, OBS, mesh replay).
- Bisect branches are `kixel-bisect/<run>/<commit>`, and the `kixel-metrics` artifact is uploaded today only from `benchmark-site`, which runs on `main` alone (`.github/workflows/nightly.yml`'s `if:` on that job), so a bisect step would upload nothing. Move writing and uploading `kixel-metrics` into a job of its own that needs `nightly` and `sizes`, runs on any ref, and has `if: ${{ !cancelled() }}`, since a skipped `sizes` would otherwise skip it and upload nothing. A targeted dispatch on `main` leaves the scheduled Nightly's state alone: the site history and Pages deploy stay main-only and run only when `benchmarks` is empty, so it does not replace the paired comparison; `sizes` uploads `nightly-size-history` only when `benchmarks` is empty, since `sh/size/nightly.sh` takes the latest completed `main` run's as the next scheduled run's size baseline (the `bench-size` report still uploads); and a targeted dispatch takes a concurrency group of its own, since the workflow's `nightly-${{ github.ref }}` group cancels in progress and would cancel a running scheduled Nightly. Verify the artifact on a dispatched branch holds each named series that exists at that commit.
- `platform.yml` already takes a boolean `benchmarks` input from `nightly.yml` (`with: benchmarks: true`); keep it apart from the new string input, so scheduled runs still run Platform's benchmarks.
- Paired groups compare against the previous scheduled Nightly's commit by default and record that base as a second observation, which doubles a bisect step's time. Recommendation: with `benchmarks` set and `bench-base` empty, run only the head and skip the regression gate, since the bisect compares commits itself; confirm that Kixel Quest reads a head-only series.

Related work edits the same file, so expect merge conflicts and merge the base before pushing: [moq-dev/moq#9854](https://github.com/moq-dev/moq/pull/9854) moves every bench target from Criterion to swole (which can rename the names and groups this maps), and [moq-dev/moq#9760](https://github.com/moq-dev/moq/pull/9760) stops running checks on pull requests. Neither adds a `benchmarks` input, so this quest stays unclaimed by them.

Verify on the real surface: dispatch the Nightly from the branch with one named benchmark and with none, and compare the jobs that ran with the scheduled Nightly's, a second independent way beside the mapping's unit test.

## Related

- [Nightly](/quest/m0/nightly/README.md) - the workflow's green-run work, which this narrows only on dispatch
- [Repeatable instruction counts](/quest/m3/repeatable-instruction-counts.md) - benchmarks whose bisect steps this makes cheaper to rerun
