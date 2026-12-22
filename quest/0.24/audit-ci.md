# [M] Audit scheduled CI and cold builds

## Goal

Scheduled, release-gate, and dispatched CI runs only essential signal, and every CI job runs warm (other workflows, test timing, the dev loop, and artifact size belong to [audit-cost](/quest/0.24/audit-cost.md)). Table every scheduled, release-gate, and dispatch job by 30-day pass rate, p50 duration, cache hit % per layer (Nix binary cache, `mbx`, `quest test` task cache), 30-day job-hours, unique bugs caught in 90 days, runner class, and non-scheduled dispatch/bisect job-hours, read from the forge API. Treat every cold build where a cache should hit, and every full-workflow bisect or agent dispatch, as a bug fixed in this PR. Root-cause always-red jobs or add follow-ups. Keep nightly within a 5-15 minute warm budget, optimize weekly suites and promote those that fit with stable verdicts, and delete redundant jobs another job on the same branch covers (release-gate jobs only when another required check on the same candidate covers them), noting measured job-hours and bugs caught. Vet speedups and regressions with `quest context perf`. Dropping a platform, feature, or release target, or changing `release-gate` membership, is a maintainer decision. Record baselines (nightly p50/p90, cache hit % per layer, job-hours), exclusions, and each weekly suite's warm time and gap in the next run's Plan. Run per [Recurring audits](/quest/README.md).

## Plan

### Baseline on 2026-12-14

[Per-job table and method](https://github.com/moq-dev/moq/pull/11819). Read the Actions REST API from November 14 at 11:00 through December 14 at 11:00 UTC, end exclusive. Split searches above 1,000 runs and paginate **all** job pages with `filter=all`. Count each executed attempt, including failures and cancellations. Exclude skips, cancellations before execution and jobs carried into a partial rerun with the same run, name and start and end times. Sum job time independently of workflow wall time. The first 100 jobs alone miss hundreds of hours. Do not infer a regression from the December 6 estimate of 845 Nightly hours.

| Scheduled workflow | Green | Wall p50 / p90 (min) | Job-hours |
| --- | ---: | ---: | ---: |
| Nightly | 0/29 | 121 / 180 | 1,341.2 |
| Smoke | 17/29 | 27 / 30 | 32.1 |
| Interop | 0/29 | 61 / 74 | 28.8 |
| TS | 12/29 | 48 / 53 | 22.2 |
| codspeed.yml (includes Instructions before rename) | 13/23 | 45 / 198 | 40.2 |
| instructions.yml | 5/5 | 60 / 80 | 5.2 |
| Video | 29/29 | 1.8 / 2.3 | 0.8 |
| GStreamer image | 4/4 | 2.7 / 2.9 | 0.2 |
| Smoke toolchain | 4/4 | 1.4 / 1.5 | 0.1 |

- Scheduled total 1,470.8 job-hours. Nightly averaged 46.2 hours, 68% on `ubuntu-24.04-arm`. Fuzz used 192.2, retired Mutants 178.5 and QUIC interop 114.2. The seven Nightlies after December 6 took 292 hours, 0/7 green, p50/p90 92/113 minutes. No limiter was profiled.
- Scheduled logs show 90.7% Nix substitutions (copies divided by copies plus local derivation builds, including generated shells, a proxy for binary cache hits), 88.0% mbx object hits among lookups (456,580 not looked up), and no `quest test` cache in Actions (`sh/dispatch.sh`). Nightly alone was 90.9% / 87.5%, rising to 94.1% mbx after December 6. Do not compare an aggregate to the old 91% single bench leg. The [latest run](https://github.com/moq-dev/moq/actions/runs/49172158894) logged 194,694 `SlowDown` occurrences and 12,230 mbx remote failures.
- Of 240,875 local Nix builds, 197,884 were in 319 Docker and release package jobs, including 100,720 `rust_*` crate builds. The runtime cache publishes only the x86 Linux packages Smoke and deploys pin. Recheck dry-run reuse under [release check timing](/quest/0.22.0/ci/release-checks-fast.md). Across all jobs, 8,139 builds were `user-environment` and 526 were `nix-shell-env`. For mbx, separate missing predictions (including the accepted eight-lockfile lookback) from lookup misses.
- Release gate before retirement used 69.9 hours across 159 runs (120 with executed jobs). The `release` merge queue used 9.6 hours, 20/26 green. Count `gh-readonly-queue/release/` separately from `main`. [Release checks](/quest/0.22.0/ci/release-checks.md) owns changes to the required set.
- Dispatches used 3,288.2 hours across 2,168 runs. The 64 full Nightly bisects used 2,985.6 and six CodSpeed bisects used 10.8. All failed. No bisect since November 29, no surviving `kixel-bisect/*` refs. The 14 `measure/*` Nightlies ran one job each (7.4 hours total). The only other Nightly was [release validation](https://github.com/moq-dev/moq/pull/10834) on `cut/0.22` (42.3 hours). After December 6 there were 43 dispatches (9.5 hours), none for Nightly or bisects. Recheck bot refs and require revived bisects to name only suspect `benchmarks` or one Nightly job.

### Weekly and check-first notes

[The split](https://github.com/moq-dev/moq/pull/11622) landed December 14 **after** the last sampled Nightly. Neither Weekly nor Nightly signal has a scheduled result yet. Measure each separately next time. The table uses successful pre-split job medians in minutes, requiring an observed mbx hit where available. Nix-only legs include setup. Fuzz builds cold. These are historical proxies, not a warm Weekly run. The 15-minute target applies to the whole nightly path.

| Weekly suite | Minutes | Gap to check |
| --- | --- | --- |
| Rust benchmark tests / application tests / binding runners | 26.6 / 29.4 / 34.2 | All exceed 15 |
| Rust targets / shared / supplemental / standalone | 46.6 / 34.5 / 30.6 / 37.0 | Targets and standalone have only 3 and 2 passes |
| Session / track / relay session | 28.0 / unknown / 21.4 | One session pass, [no track pass](https://github.com/moq-dev/moq/issues/12019) |
| io_uring / JS / browser smoke | 14.3 / 14.0 / 33.7 | io_uring p90 32.6, JS 18/29 green |
| Swift binding runner / benchmark site | unknown / 1.0 | New standalone Swift job, site needs the reports |
| Audio / video quality | 54.9 / 11.2 | Video 7/7 but up to 18 minutes |
| Rust / JS / Go / Python audit | 1.5 / 1.4 / 5.2 / 1.5 | Time-based checks, all had failures |
| Rust / JS coverage | 23.6 / 2.6 | Rust instrumented, JS 22/29 green |
| Mesh replay 4 / 6 | 17.4 / 21.0 | Both exceed 15 |
| TLA+ resume / warm / rest / credit / subscribe / subscribe dedup three | 7.6 / 0.4 / 32.7 / 0.5 / 0.4 / 0.4 | Marker hits hide full checks, maxima 47 / 70 / 180 / 22 / 104 / 96 |
| Fuzz | 8.0–15.0, sessions 28.3–28.5, qmux 22.5 | No warm instrumented build |
| Drill sensitivity / route bench / steady | 18.6 / 33.8 / 48.5 | All exceed 15 |
| Miri / Miri seeds | 40.1 / 39.2 | Both exceed 15 |

Decided 2026-12-14 (afk, /quest-afk): publish the Linux `swole` tool with the dev-shell closures and run it via this flake. Check that the next Instructions and Weekly logs substitute it. Keep the separate [instruction build reproducibility work](https://github.com/moq-dev/moq/issues/10194) intact.

- [mbx added cargo-fuzz support](https://github.com/jdx/mr-boxington/pull/1112) on December 7. Hosted mbx 2.0.1 predates it. Check the first release containing it and actual hosted version, then verify the maintainer's dated nightly and Cargo shim in `sh/rs/fuzz.sh` and `suite-fuzz.yml`. The [dev-shell fallback](https://github.com/moq-dev/moq/pull/11708) alone keeps rustup on CI. [Fuzz sharing](https://github.com/moq-dev/moq/issues/10258) owns eliminating repeated builds.
- Recheck [Nightly triage](/quest/0.22.0/ci/nightly/README.md), [Interop](/quest/0.22.0/interop-green/README.md), [WinGet submissions](https://github.com/moq-dev/moq/issues/12020), [scoped batches and tiers](https://github.com/moq-dev/moq/pull/12852), [mbx cache verification](/quest/0.22.0/ci/mbx-b2-verify.md), [throttled probes](/quest/0.22.0/ci/mbx-doctor-throttled.md) and Nix cache deployment ([#12189](https://github.com/moq-dev/moq/pull/12189)) before filing anything again. The settled weekly tier remains signal-only. No same-branch replacement was demonstrated.

## Role

- advice

## Scheduled

- 2026-12-21 - one week after the previous run

## Required

- [Cycle cut](/quest/0.24/cycle-cut.md) - next cycle
