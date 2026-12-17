# [M] Resolve the first 30-day Shipping sizes comparison

## Goal

Account for every regression flagged on the first complete 30-day Shipping sizes comparison on `main` (on or after 2026-12-18) by fixing unintended growth or assigning each remaining cause an active owner and measured resolution, while keeping all series, features, targets, and the 5% previous-report and 10% rolling thresholds intact.

Non-goals: granting blanket growth waivers, raising the 5% or 10% thresholds, dropping any tracked series or target, rewriting `Misses::judge` standalone (rejected by the maintainer on 2026-12-14), or dispatching Nightly manually.

## Plan

Imported 2026-12-15 from [moq-dev/moq#12035](https://github.com/moq-dev/moq/issues/12035).

Decided 2026-12-14 ([maintainer](https://github.com/moq-dev/moq/pull/11833#issuecomment-7714902447)): ✅ track the Dec 18 comparison and native attribution independently of the JS IETF object trim ([moq-dev/moq#12031](https://github.com/moq-dev/moq/issues/12031), fixed in [moq-dev/moq#12076](https://github.com/moq-dev/moq/pull/12076)) and the next cost audit, with no growth waiver; reject a standalone `Misses::judge` rewrite (its two arm64 relay bodies of 27,396 and 25,464 bytes are too small to explain the archive gap). Preserve the [approved native backend](https://github.com/moq-dev/moq/pull/10365).

Context: the [December cost audit](https://github.com/moq-dev/moq/pull/11833) projected Dec 8 bytes against Nov 18 and flagged 36 of 49 comparable keys (including all five initial JS bundles in raw/gzip/brotli). That was a projection; the real verdict requires the actual complete 30-day comparison once Nightly publishes it on or after 2026-12-18.

Approach:

1. **Read actual anchors**: inspect the `nightly-size-history` artifact from the first complete Shipping sizes run on `main` on or after 2026-12-18 and run `sh/size/report.py` with its preceding history to identify both anchors (a skipped job or missing producer is not a clean comparison).
2. **Attribute every flagged key**:
   - Separate the Nov 27 JS step and Dec 3 native `rind` crypto step from new growth, and check when each step rolls off the 30-day moving anchor.
   - For JS bundles, use `sh/size/bundles.ts` and the static import graph.
   - For native packages, compare release archives, then matching profiling builds with `size -A` and `nm -S -C --defined-only`, accounting for crate moves and rechecking track code if [the track-lock work](https://github.com/moq-dev/moq/pull/11546) has landed.
3. **Resolve each cause**:
   - Report every affected key, byte delta, root cause, and resolution.
   - Fix small unintended growth inline, link existing fixes, file follow-up issues for uncovered structural fixes, and escalate any residual intentional trade-off or acceptance choice to the maintainer with the measured shortfall.

Public API: none. Wire: none.

## Waiting

- moq-dev/moq: wait for the first complete 30-day Shipping sizes report on `main` on or after 2026-12-18 without dispatching Nightly manually; verify via the `nightly-size-history` artifact (including on a growth failure) that both the current report and a prior complete report at least 30 days old exist.

## Scheduled

- 2026-12-18 - earliest date a complete Shipping sizes run on `main` has a 30-day anchor against Nov 18

## Closes

- [#12035](https://github.com/moq-dev/moq/issues/12035)
