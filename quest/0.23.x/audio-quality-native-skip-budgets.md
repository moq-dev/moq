# [S] Re-measure the native player skip ceilings under episode counting

## Goal

Every native `player_skips_per_min` ceiling in `test/audio-quality/budgets.json` is measured from skips counted once per continuous late episode, so a native row breaches its ceiling once it skips more than the file's rule allows for noise. `native-aac-44100-congestion` (12) and `native-opus-48000-congestion` (15) were measured when every resumed packet of one catch-up counted, so they are looser than the file's rule allows.

Non-goals: changing what `skips` counts; re-measuring any other key; enforcing the native rows in Weekly, which still report only.

## Plan

Decided 2026-12-31 (maintainer, PR [#15070](https://github.com/moq-dev/moq/pull/15070)): ✅ keep episode counting in `skips` and re-measure the native ceilings from seven scheduled Weekly ARM runs (rejected: a separate episode counter; keeping per-jump counting).

- Read `player_skips_per_min` for every native row from the `audio-quality-run` artifacts of the first seven scheduled Weekly runs on `main` (`ubuntu-24.04-arm`) whose commit contains #15070, planned as 2027-01-03 to 2027-02-14. If #15070 lands after the first date, move the `## Scheduled` date to match.
- Every row needs seven clean measurements. If a run voided a row or never recorded it, record that row's other values here, move the `## Scheduled` date to the day after the next Weekly run, and take the replacement from it.
- Artifacts last 45 days, so the first expires on 2027-02-17, and seven runs are retained together only for the three days after each Weekly run. If the quest starts too late to read the first, move the date to the day after the next Weekly run and use the seven runs ending there.
- Apply the `note`'s native rule to `native-aac-44100-congestion` and `native-opus-48000-congestion`: the worst run times 1.25, plus the 2.2 skips/min native hiccup, rounded up to two significant figures. The other twelve native rows sit at 2.2, the hiccup alone, so they cannot tighten.
- Lower the ceilings the rule tightens. If the rule gives a row more than its current ceiling, find the cause instead of raising it.
- Record the runs, the rule, and the counting change in the `note`.

Verify with `just test audio-quality --runtimes native --enforce` and `just check`. The native rows are report-only because some lag and recovery ceilings do not hold on every run, so a breach of one of those does not block this quest.

Public API: none. Wire: none.

## Scheduled

- 2027-02-15 - the seventh scheduled Weekly run after PR #15070's episode-counted native skips land is 2027-02-14 (runs 2027-01-03 through 2027-02-14)

## Related

- [Budget clicks, buzz, and clipping on live browser audio-quality rows](/quest/0.23.x/audio-quality-artifact-budgets.md) - reads the same Weekly artifacts for the browser rows
- [#15070](https://github.com/moq-dev/moq/pull/15070) - counts one native skip per late episode
