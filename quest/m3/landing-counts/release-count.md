# [S] The release checks count what no batch has

## Goal

`release-checks.yml` calls the [batch count](/quest/m3/landing-counts/batch-count.md) suite on the candidate. It counts the range from that suite's newest tested run to the candidate, so a landing from the last batch window is counted before it ships. A regression fails the release check, and the suite's failure files its m0 quest the same way a batch's does.

## Plan

Settled in the [epic](/quest/m3/landing-counts/README.md): the release checks run the count suite over its range.

- The release candidate shares the suite's history with the batches. A failed run still counts as tested, so after the regression's m0 quest is settled, a rerun has an empty range and passes. What holds the release is the open m0 quest, not the red run.
- The range is usually empty or a few landings, since a batch has typically just counted most of it, which keeps the suite inside the release checks' 20-minute target. A range that selects everything (a toolchain or pin bump) takes longer. Record its time in [release-checks-fast](/quest/m3/ci/release-checks-fast.md)'s table rather than leaving it out.
- A backport's candidate is on `release`, not `main`. Its range is the previous release's commit to the candidate.

Public API: none. Wire: none.

## Waiting

- Maintainer: a release check's count can pass a regression. A failed run counts as tested, and for a promotion the regression comes from the candidate's own `main` landings, which kixel-ai/quest's red-suites files no m0 quest for when the refusal is blamed on the candidate, so a retry counts an empty range and passes. The batch run also counts as tested before its filing PR reaches `main`, which is all the m0 gate reads. And release-check runs sit on `release`, off `main`'s first-parent history, so a batch based on one bisects a chain that isn't first-parent. Found re-reviewing [moq-dev/moq#10141](https://github.com/moq-dev/moq/pull/10141) and [moq-dev/moq#10173](https://github.com/moq-dev/moq/pull/10173). What should the release check count?
  - Backports only (Recommended) - a promotion is pinned by release-check-target to a commit whose Nightly suites all passed, so its range is empty by design anyway. The release check counts a backport's range on `release`, and a direct cut (a tag or dispatch) whose candidate has no passing count evidence, and records counts for its candidate without moving the batch checkpoint, which advances past a red run only once its m0 quest is on `main`.
  - Promotions and backports - keep both in scope, but a release-check run advances the checkpoint only when it passes, and only runs on `main`'s first-parent history are batch checkpoints, so the next batch counts a failed range and files its m0 quest.

## Required

- [Every release candidate runs moq's release checks](/quest/m0/release-checks.md) - creates `release-checks.yml`, which calls this suite
- [Nightly batches count each range and bisect a regression to its landing](/quest/m3/landing-counts/batch-count.md) - the suite it calls
