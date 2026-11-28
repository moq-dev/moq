# [M] Nightly reruns only the benchmarks it is asked for

## Goal

`.github/workflows/nightly.yml` declares a `benchmarks` `workflow_dispatch` input (type `string`) and runs only the jobs that produce the named benchmarks, or everything when it is empty. A scheduled run, a dispatch without the input, and a dispatch with it empty are the Nightly they are today.

The consumer is Kixel Quest's regression bisect, which dispatches the Nightly on each step's commit and names the benchmarks still in question, one per line, as `metrics.json` names them (`BENCHMARKS` in [`src/regressions.ts`](https://github.com/kixel-ai/kixel.quest/blob/main/src/regressions.ts)). It reads the workflow file at that commit and sends the input only when it declares one of type `string`, so a Nightly without it is rerun whole, which is what the 12 bisect dispatches that prompted this did.

Non-goals: bisecting failed jobs (Kixel Quest dropped it) and the benchmarks' own timing or the paired comparison.

## Plan

Decided 2026-11-28 (maintainer, /quest-plan from kixel.quest's /quest-run): ✅ m3, since a named consumer waits on it: Kixel Quest's bisect (rejected: m4 as tooling nobody waits on; drop). Source: the follow-up of [kixel-ai/kixel.quest#254](https://github.com/kixel-ai/kixel.quest/pull/254) (planned in [#250](https://github.com/kixel-ai/kixel.quest/pull/250)), kept by the maintainer 2026-11-27 at its `/quest-merge` pick (✅ keep; rejected: drop):

> `nightly.yml` declares a `benchmarks` `workflow_dispatch` input (type string) and runs only the jobs that produce the named benchmarks, or everything when it's empty. Until then, moq's metric bisect steps still run the whole Nightly.

Guidance, for the implementer to confirm against the tree:

- Names are the series names `just gh benchmark-report nightly-metrics` writes to `kixel-metrics/metrics.json` ([`sh/gh/bench-report.py`](/sh/gh/bench-report.py)). The input holds them newline-separated, up to GitHub's 65,535 characters for all inputs together; Kixel Quest ends a bisect that would exceed it, so the workflow needs no length handling.
- Selection is per matrix job of `nightly`: a job with `benchmark: true` runs when a named benchmark comes from its artifact group. Derive the name-to-job mapping from the sources that build the names, not a second list to keep in step. A name no job produces fails the run loudly instead of running nothing and reporting success, which a bisect would read as the regression gone.
- With names given, the non-benchmark jobs of `nightly` (audits, coverage, OBS, mesh replay) and the other workflows it calls have no benchmark to produce, so they skip.
- Decide what a partial run publishes: `benchmark-site` must not record a partial run in the cross-night history, and the `kixel-metrics` artifact holds only the named series, which a bisect step reads.
- A group's paired base (`bench-base`) works as before for the jobs that run.

Related work edits the same file, so expect merge conflicts and merge the base before pushing: [moq-dev/moq#9854](https://github.com/moq-dev/moq/pull/9854) moves every bench target from Criterion to swole (which can rename the names and groups this maps), and [moq-dev/moq#9760](https://github.com/moq-dev/moq/pull/9760) stops running checks on pull requests. Neither adds a `benchmarks` input, so this quest stays unclaimed by them.

Verify on the real surface: dispatch the Nightly from the branch with one named benchmark and with none, and compare the jobs that ran with the scheduled Nightly's, a second independent way beside the mapping's unit test.

## Related

- [Nightly](/quest/m0/nightly/README.md) - the workflow's green-run work, which this narrows only on dispatch
- [Repeatable instruction counts](/quest/m3/repeatable-instruction-counts.md) - benchmarks whose bisect steps this makes cheaper to rerun
