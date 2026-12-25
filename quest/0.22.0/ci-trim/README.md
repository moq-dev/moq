# Trim redundant and over-scheduled CI

## Goal

Cut recurring and push CI compute by ~50-70% (~12k+ job-min/wk, including >1,200 scarce macOS min/wk) by deleting duplicate checks, `instructions.sh`-overlapped paired wall-clock benchmarks, hand-rolled mutation testing, and brittle YAML-mirroring/shell-stub tooling meta-tests, and moving heavy non-PR suites from daily/per-push schedules to weekly or post-release cadences while keeping merge-queue checks, formal proofs, fuzzers, interop contracts, and pre-cut release verification intact.

Non-goals: weakening release-candidate checks, changing `queue-build.yml` PR coverage, dropping any shipped platform or feature, or duplicating upstream-gated [nightly-batch](/quest/0.24/nightly-batch.md) and [release-checks-fast](/quest/0.24/release-checks-fast.md) work.

## Plan

All decisions settled 2026-12-24 (maintainer, `/quest-plan` test & CI pruning audit). Each child quest is independent and lands in its own PR without blocking on `kixel-ai/quest`.

## Related

- [Nightly batches scoped to what changed](/quest/0.24/nightly-batch.md) - aligned with the weekly/daily cadence cuts here
- [moq's release checks take about 20 minutes](/quest/0.24/release-checks-fast.md) - release-candidate wall-time optimization
- [Consolidate brittle, white-box, and redundant test suites](/quest/0.22.0/test-consolidation/README.md) - sibling test-code pruning epic
