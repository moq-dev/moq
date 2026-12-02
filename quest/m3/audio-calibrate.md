# [S] Re-measure every audio ceiling after the playout rule lands

## Goal

`test/audio-quality/budgets.json` carries every browser and native row's
ceilings re-measured, by the rule in its note, from seven scheduled Nightly
runs on a `main` that includes the whole audio playout epic, finished by
[moq-dev/moq#9475](https://github.com/moq-dev/moq/pull/9475). The rows budget
steady-state lag, the time audio takes to return to the clock after a
disturbance, the player's own trims and skips, and underruns as measured,
and the note says the rule is in them.

## Plan

Planned 2026-11-09 (maintainer, /quest-plan) for the stretch model. This
replaced two waits that were calibrating a player the model changes: the
chromium re-measure after
[moq-dev/moq#8058](https://github.com/moq-dev/moq/pull/8058) and the native
one after [moq-dev/moq#8308](https://github.com/moq-dev/moq/pull/8308).

Moved 2026-11-13 (maintainer, /quest-plan) to m3 behind the epic: ✅ the cut
waits on the playout rule, not on a week of Nightlies to re-budget ceilings
that ship nothing (rejected: calibrating in m2 with the epic). Nights before
[moq-dev/moq#9475](https://github.com/moq-dev/moq/pull/9475), which finishes
the epic, merges do not count; this supersedes the same day's
decision to wait only for the congestion fix.

Carried decisions:

- 2026-11-07 (maintainer, on #8058): ✅ land the player change, then measure
  (rejected: hold it until Nightly ceilings are in). The goal is judged by
  the rows alone, with no listening run.
- 2026-11-09 (maintainer, on
  [moq-dev/moq#8308](https://github.com/moq-dev/moq/pull/8308#issuecomment-6730322286)):
  ✅ budget `trimmed_ms_per_min` and `player_skips_per_min` (rejected:
  budgeting accelerates as discarded audio), and ✅ the nightly runner's
  playback benchmarks count as the quiet-host run (rejected: naming another
  host).

The rule: the worst of seven clean nights times 1.25, plus the documented
runner hiccup, rounded to two significant figures. A developer run is not
that calibration. Keep each night's rows in the PR body.

What to report rather than budget, since each means the rule is not doing its
job there: a steady-state `av_lag_ms` p50 more than a frame off zero on any
row; audio not back on the clock within about 2 s of a disturbance; native
Opus `step` still filing the 26 to 27 underruns a minute it has since #8507,
against 0 before.

Native rows stay report-only; enforcing them belongs to
[Audio outlives video under bufferbloat](/quest/m4/audio-bufferbloat-av.md).

Decided 2026-12-02 (maintainer, /quest-run): ✅ keep the seven-night rule:
reuse the clean 11-27 to 11-30 rows (46038678705, 46162157084, 46281080323,
46499174170) kept in
[moq-dev/moq#10189](https://github.com/moq-dev/moq/pull/10189)'s body and add
the next three clean scheduled Nightly runs (rejected: seven fresh nights after
[moq-dev/moq#10037](https://github.com/moq-dev/moq/pull/10037), a week longer;
calibrating from the four now, which breaks the rule in the budget file's
note). 11-23 and 11-24 uploaded no artifact; 11-25 and 11-26 carried
regressions fixed by 11-27, so none of them count.

## Waiting

- moq-dev/moq: three more clean scheduled Nightly runs on `main` with an
  `audio-quality-run` artifact, from the 12-01 run on (46804888103 was queued
  at 12-02 03:45 UTC). Clean means no regression that a later fix on `main`
  removes, as 11-25 and 11-26 carried. Check with
  `gh run list -R moq-dev/moq --workflow nightly.yml --event schedule --branch main --created '>=2026-12-01'`
  and, for each completed run,
  `gh run download <id> -R moq-dev/moq -n audio-quality-run -D .tmp/audio-<id>`,
  then read its `grade.md` and `*.summary.json`. Save each run's rows into
  [moq-dev/moq#10189](https://github.com/moq-dev/moq/pull/10189)'s body before
  its artifact expires (7 days). Never dispatch a Nightly by hand.
