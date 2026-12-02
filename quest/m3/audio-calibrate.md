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

## Waiting

- Maintainer: only four clean scheduled Nightly runs on `main` since
  [moq-dev/moq#9475](https://github.com/moq-dev/moq/pull/9475) carry an
  `audio-quality-run` artifact: 11-27 to 11-30 (46038678705, 46162157084,
  46281080323, 46499174170), all within budget. 11-23 and 11-24 uploaded none;
  11-25 and 11-26 carried regressions fixed by 11-27 (native Opus trimming 350
  to 760 ms/min with target p95 510 to 850 ms on both nights, and 11-26's
  chromium Opus underrun storm, up to 1306 underruns/min). No scheduled run had
  landed for 12-01 by 12-02 03:10 UTC. Every night's rows are kept in
  [moq-dev/moq#10189](https://github.com/moq-dev/moq/pull/10189)'s body, since
  the artifacts expire after 7 days. How should the seven nights be made up?
  - Add the next three clean scheduled nights (Recommended) - keeps the rule's
    seven, reusing 11-27 to 11-30 from the PR body after their artifacts expire
  - Seven fresh nights after moq-dev/moq#10037 (merged 12-01) - no pre-fix night,
    a week longer, though its 100 ms run matched the clean nights on the bursty rows
  - Calibrate now from the four - ships sooner, but breaks the seven-night rule
- moq-dev/moq: the scheduled Nightly runs that make up the seven. Find them with
  `gh run list --workflow nightly.yml --event schedule` and download each with
  `gh run download <id> -n audio-quality-run` as it lands, keeping its rows in
  the PR body. Never dispatch the nightly by hand.
