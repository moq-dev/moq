# [S] The release checks count what no batch has

## Goal

`release-checks.yml` calls the [batch count](/quest/m3/landing-counts/batch-count.md) suite on the candidate. It counts the range from that suite's newest tested run to the candidate, so a landing from the last batch window is counted before it ships. A regression fails the release check, and the suite's failure files its m0 quest the same way a batch's does.

## Plan

Settled in the [epic](/quest/m3/landing-counts/README.md): the release checks run the count suite over its range.

- The release candidate shares the suite's history with the batches. A failed run still counts as tested, so after the regression's m0 quest is settled, a rerun has an empty range and passes. What holds the release is the open m0 quest, not the red run.
- The range is usually empty or a few landings, since a batch has typically just counted most of it, which keeps the suite inside the release checks' 20-minute target. A range that selects everything (a toolchain or pin bump) takes longer. Record its time in [release-checks-fast](https://github.com/moq-dev/moq/pull/10094)'s table rather than leaving it out.
- A backport's candidate is on `release`, not `main`. Its range is the previous release's commit to the candidate.

Public API: none. Wire: none.

## Waiting

- moq-dev/moq: [moq-dev/moq#10094](https://github.com/moq-dev/moq/pull/10094)'s `quest/m0/release-checks.md` has landed, so `release-checks.yml` exists. Check that the quest is deleted on `main`.

## Required

- [Nightly batches count each range and bisect a regression to its landing](/quest/m3/landing-counts/batch-count.md) - the suite it calls
