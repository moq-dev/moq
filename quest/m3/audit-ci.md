# [M] Audit scheduled CI and cold builds

## Goal

Scheduled, release-gate, and dispatched CI runs only essential signal, and every CI job runs warm (other workflows, test timing, the dev loop, and artifact size belong to [audit-cost](/quest/m3/audit-cost.md)). Table every scheduled, release-gate, and dispatch job by 30-day pass rate, p50 duration, cache hit % per layer (Nix binary cache, `mbx`, `quest test` task cache), 30-day job-hours, unique bugs caught in 90 days, runner class, and non-scheduled dispatch/bisect job-hours, read from the forge API. Treat every cold build where a cache should hit, and every full-workflow bisect or agent dispatch, as a bug fixed in this PR. Root-cause always-red jobs or add follow-ups. Keep nightly within a 5-15 minute warm budget, optimize weekly suites and promote those that fit with stable verdicts, and delete redundant jobs another job on the same branch covers (release-gate jobs only when another required check on the same candidate covers them), noting measured job-hours and bugs caught. Vet speedups and regressions with `quest context perf`. Dropping a platform, feature, or release target, or changing `release-gate` membership, is a maintainer decision. Record baselines (nightly p50/p90, cache hit % per layer, job-hours), exclusions, and each weekly suite's warm time and gap in the next run's Plan. Run per [Recurring audits](/quest/README.md).

## Plan

Baselines from the 2026-12-06 run (window 2026-11-06 to 2026-12-06, read from the Actions REST API):

- Nightly (`nightly.yml`, scheduled): 0 of 30 runs green, wall clock p50 131 min and p90 180 min, about 28 job-hours a run (845 a month), 72% of it on `ubuntu-24.04-arm`. The largest groups per month: Fuzz 151 job-hours (30 targets, each compiling cold), TLA+ 53, Mutants 51, Audio quality 24, the Rust bench legs 15 to 23 each.
- Other scheduled workflows, per month: Smoke 36 job-hours (60% green, no job red most days), Interop 29 (0 of 30 green), TS 22 (57% green), Instructions 19 (p50 71 min), Video 1, GStreamer image and Smoke toolchain updates under 1.
- Rust cache (mbx on B2): about 91% object hits on a Nightly bench leg, with thousands of `503 SlowDown` lines a job.
- No weekly tier exists yet, so no suite has a warm time to record.

Check first next run:

- Kixel Quest dispatched 64 full Nightly runs as bisect steps on `kixel-bisect/*` branches from 2026-11-25 to 2026-11-29: 2,985 job-hours (about 218 jobs and 47 job-hours each, against a scheduled run's 28), 3.5 times a month of scheduled Nightly. None could finish green, since Nightly was already red. They stopped when kixel.quest deleted its regression investigations (kixel-ai/kixel.quest@664cdcd). The 64 leftover `kixel-bisect/regressions/*` branches were deleted after this run, leaving none; check none came back. Recount `workflow_dispatch` runs on bot-created branches, and check any revived bisect passes a scope (the Instructions `benchmarks` input, or one Nightly job).
- Fuzz builds still compile cold: the maintainer picked the flake's dated nightly for them, but mbx bypasses cargo-fuzz's `-Cpasses=sancov-module` compilations ([moq-dev/moq#10258](https://github.com/moq-dev/moq/issues/10258#issuecomment-7470570095)). Check whether mbx models `-C passes` yet, and if so whether the pin landed.
- Dispatches on `measure/*` branches edit `nightly.yml` down to one job first; they are scoped, not a bug.

Owned elsewhere, so recheck rather than refile: Nightly's always-red jobs and daily triage ([scheduled CI passes](/quest/m3/ci/nightly/README.md)), Interop ([interop green](/quest/m3/interop-green/README.md)), the 6-hour scoped batches, tiers, and the 15-minute budget ([nightly batch](/quest/m3/ci/nightly-batch.md)), B2 throttling ([mbx-b2-verify](/quest/m3/ci/mbx-b2-verify.md), [moq-dev/moq#11296](https://github.com/moq-dev/moq/pull/11296)), release-candidate checks ([release checks](/quest/m3/ci/release-checks.md)), fuzz build sharing ([moq-dev/moq#10258](https://github.com/moq-dev/moq/issues/10258)).

## Role

- advice

## Required

- [Release cut](/quest/m3/release/cut.md) - the release in flight ships before this run starts

## Scheduled

- 2026-12-13 - one week after the previous run
