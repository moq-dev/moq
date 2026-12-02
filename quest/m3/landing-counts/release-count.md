# [S] The release checks count what no batch has

## Goal

`release-checks.yml` calls the [batch count](/quest/m3/landing-counts/batch-count.md) suite on a backport's candidate, and on a direct cut (a tag or dispatch) whose candidate has no passing count, so a landing no batch has counted is counted before it ships. A promotion skips the count: kixel-ai/quest's release-check-target pins it to a `main` commit whose Nightly suites all passed, so its range is empty by design. A regression fails the release check, and the suite's failure files its m0 quest the same way a batch's does.

## Plan

Settled in the [epic](/quest/m3/landing-counts/README.md): the release checks run the count suite over its range.

Decided 2026-12-02 (maintainer, `/quest-run`): ✅ count backports, plus direct cuts that have no passing count (rejected: every promotion, since a failed run counted as tested, so a promotion's retry counted an empty range and passed a regression that kixel-ai/quest's red-suites files no m0 quest for when the refusal is blamed on the candidate). Found re-reviewing [moq-dev/moq#10141](https://github.com/moq-dev/moq/pull/10141) and [moq-dev/moq#10173](https://github.com/moq-dev/moq/pull/10173).

- A backport's candidate is on `release`, not `main`. Its range is the previous release's commit to the candidate.
- A direct cut's range runs from the suite's newest passing run on `main`'s first-parent history to the candidate.
- A release-check run records counts for its candidate but never moves the batch checkpoint: its runs sit on `release`, off `main`'s first-parent history, so a batch based on one would bisect a chain that isn't first-parent. The batch checkpoint advances past a red batch run only once that run's m0 quest is on `main`, so a red run never counts as tested before the m0 gate can see it.
- The range is usually empty or a few landings, which keeps the suite inside the release checks' 20-minute target. A range that selects everything (a toolchain or pin bump) takes longer. Record its time in [release-checks-fast](/quest/m3/ci/release-checks-fast.md)'s table rather than leaving it out.

Public API: none. Wire: none.

## Required

- [Every release candidate runs moq's release checks](/quest/m0/release-checks.md) - creates `release-checks.yml`, which calls this suite
- [Nightly batches count each range and bisect a regression to its landing](/quest/m3/landing-counts/batch-count.md) - the suite it calls
