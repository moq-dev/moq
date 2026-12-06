# [S] The release checks count what no batch has

## Goal

`release-checks.yml` calls the [batch count](/quest/m3/landing-counts/batch-count.md) suite on a backport's candidate, and on a promotion's or direct cut's (a tag or dispatch) candidate unless a passing count already covers its commit, so a landing no batch has counted is counted before it ships. A regression fails the release check, and the suite's failure files its m0 quest the same way a batch's does.

## Plan

Settled in the [epic](/quest/m3/landing-counts/README.md): the release checks run the count suite over its range.

Decided 2026-12-02 (maintainer, `/quest-run`): ✅ count backports, plus promotions and direct cuts that no passing count covers, revising the same day's skip for promotions (rejected: every promotion, since a failed run counted as tested, so a promotion's retry counted an empty range and passed a regression that kixel-ai/quest's red-suites files no m0 quest for when the refusal is blamed on the candidate; skipping promotions and requiring kixel-ai/quest's release-check-target to pin them to a commit whose count passed, since [release checks](/quest/m3/ci/release-checks.md) no longer limits releases to a nightly-green commit, so a promotion queued right after a regression lands could ship uncounted). Found re-reviewing [moq-dev/moq#10141](https://github.com/moq-dev/moq/pull/10141) and [moq-dev/moq#10173](https://github.com/moq-dev/moq/pull/10173).

- A backport's candidate is on `release`, not `main`. Its range is the previous release's commit to the candidate. A backport's m0 quest names its base, candidate, and the rows that rose. When the maintainer accepts the regression by deleting that quest with the decision recorded, a retry passes those rows unless one rose further over the same base; any other row still fails. Without that, every retry would compare against the same base and fail forever.
- A promotion's or direct cut's candidate is a commit on `main`'s first-parent history. A passing count whose range ends at or after the candidate and starts before it covers it, and the count is skipped. Otherwise its range runs from the newest passing count at or before the candidate to the candidate. A tag on an older commit is never compared against counts that later landings lowered.
- A release-check run records counts for its candidate but never moves the batch checkpoint, so the checkpoint stays one series of batch runs on `main`'s first-parent history (a backport's run is on `release`, which a batch must never bisect through). The batch checkpoint advances past a red batch run only once that run's m0 quest is on `main`, so a red run never counts as tested before the m0 gate can see it.
- The range is usually empty or a few landings, which keeps the suite inside the release checks' 20-minute target. A range that selects everything (a toolchain or pin bump) takes longer. Record its time in [release-checks-fast](/quest/m3/ci/release-checks-fast.md)'s table rather than leaving it out.

Public API: none. Wire: none.

## Required

- [Every release candidate runs moq's release checks](/quest/m3/ci/release-checks.md) - creates `release-checks.yml`, which calls this suite
- [Nightly batches count each range and bisect a regression to its landing](/quest/m3/landing-counts/batch-count.md) - the suite it calls
