# [S] The release checks count what no batch has

## Goal

A release candidate never ships a `main` landing that no [batch count](/quest/m3/landing-counts/batch-count.md) has counted. `release-checks.yml` runs no count of its own: it finds the newest `main` commit the candidate contains (`git merge-base <candidate> origin/main`), and if the batch checkpoint is behind that commit, it runs the ordinary batch count up to it in Nightly's concurrency group and reports that run's result. A regression fails the release check, and the batch run files its `0-urgent` quest as any batch does. The check stays red on rerun until that quest is on `main`; from then on the [release checks](/quest/m3/ci/release-checks.md)' `0-urgent` gate holds the release until the quest is settled.

## Plan

Settled in the [epic](/quest/m3/landing-counts/README.md): the release checks have the count suite cover the candidate's landings.

Decided 2026-12-06 (maintainer, [comment](https://github.com/moq-dev/moq/pull/10288#issuecomment-7464781668), after `/quest-advice`, superseding the 2026-12-02 decisions to count backports, promotions, and direct cuts over their own ranges): ✅ the release check runs the batch count up to the candidate's merge base with `main`, only when the checkpoint is behind it (rejected: accepting round 6's four findings on per-kind ranges; fixing only the promotion's merge-parent lookup and release-plz PRs; dropping the release count). This deletes the per-kind ranges, the rule that a passing count covering a commit skips it, and the retry that passes rows of an accepted backport regression. A backport's own change is counted where it landed on `main`, and a release-plz PR's merge base is the `main` commit its release last promoted, so neither needs a range of its own.

- **Merge base.** A promotion or cut is a merge commit on `release` whose second parent is the `main` commit it promotes, a backport sits on `release` above the last promotion, and a direct cut's tag is on `main` itself, so `git merge-base` names the right `main` commit for each without branching on kind. The batch run's range ends there, on `main`'s first-parent history, so a bisect never walks `release`.
- **Checkpoint.** The batch run is an ordinary batch: it counts from the suite's checkpoint (its newest tested run with no unfiled red Instructions run at or before it, so a later green batch never skips a red run still waiting on its quest), moves the checkpoint, and is held to the batch count's rule that a red run counts as tested only once its `0-urgent` quest is on `main`, meaning the filer's quest for this suite naming that run's ID, since Nightly's suites share one workflow run ID (decided 2026-12-06 on [moq-dev/moq#10272](https://github.com/moq-dev/moq/pull/10272)). When the checkpoint already covers the merge base, the check passes without running the suite. An open `0-urgent` quest, not a red run, is what holds the release, through the [release checks](/quest/m3/ci/release-checks.md)' `0-urgent` gate (decided 2026-12-06 on [moq-dev/moq#10272](https://github.com/moq-dev/moq/pull/10272), since kixel-ai/quest dropped its `quest check --release` on 2026-12-04).
- **Concurrency.** The run joins Nightly's concurrency group (`cancel-in-progress: false`), so it never counts a range a scheduled batch is counting at the same time, and the next scheduled batch counts only what landed after it.
- **Time.** The range is usually empty or a few landings, which keeps the check inside the release checks' 20-minute target. A range that selects everything (a toolchain or pin bump) takes longer. Record its time in [release-checks-fast](/quest/m3/ci/release-checks-fast.md)'s table rather than leaving it out.
- **Backports.** Add a line to [RELEASE.md](/RELEASE.md)'s backport rule when this lands: queue a backport's port into `release` only once the batch checkpoint covers its `main` landing, so a regression it brings is filed in `0-urgent`, where the `0-urgent` gate holds the port, before it can ship. A red batch that has run but whose quest is not on `main` yet holds the checkpoint, and the candidate's merge base can be an older, covered commit, so having run is not enough.

Public API: none. Wire: none.

## Waiting

- kixel-ai/quest: [kixel-ai/quest#1489](https://github.com/kixel-ai/quest/issues/1489) lands, so the shared batch step runs on a named `main` commit, counts that run as tested, and files its red suites as from a scheduled run; today it tests only `main`'s tip and counts only `schedule` runs. Check that the issue is closed and that `quest/m0/ci/nightly-batch.md` and `quest/m0/ci/red-suites.md` there describe it.

## Required

- [Every release candidate runs moq's release checks](/quest/m3/ci/release-checks.md) - creates `release-checks.yml`, which runs this count
- [Nightly batches count each range and bisect a regression to its landing](/quest/m3/landing-counts/batch-count.md) - the batch count it runs
