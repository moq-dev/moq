# [M] Enforce the A/V bufferbloat budgets and the native pulse rows

## Goal

The weekly `A/V under bufferbloat` step (`just test audio-quality --av`, audio
beside a three-rung video ladder through the `av-bloat` and `av-staircase`
shaper profiles) runs under `--enforce`, against budgets measured from
scheduled runs, covering audio's underrun, skip, and trim ceilings,
and video's freeze count and longest freeze, recovery after the rate comes
back, downgrade and top-rung upgrade time, and rung reversals per rate step.
It also enforces the native `pulse` audio-quality rows once their
intermittent stall is root-caused.

## Plan

Decided 2026-12-04 (maintainer, `/quest-plan` on proving MoQ works): ✅ moved from `m4` to `m3` and expanded from audio-only gating to also gate live video freeze/recovery metrics (inter-frame gaps past `2 * frame_interval`, max freeze duration, and recovery time after congestion clears) and a multi-rung ABR bandwidth-staircase row (downgrade speed below stall bound, bounded rung oscillation per step, audio continuity throughout, and top-rung recovery when bandwidth returns), with ceilings calibrated from Nightly baselines rather than arbitrary constants (rejected: keeping video freezes and ABR ungated; relying solely on existing audio-quality and offline VMAF). Complements the deterministic [player replays](/js/watch/src/playback.test.ts) in CI.

The rows, their metrics (`test/audio-quality/clients/js/src/video.ts`), and
the report-only weekly step exist. What remains:

- Once seven scheduled runs on `main` carry the step, download their
  `audio-quality-run` artifacts and add a `budgets.json` row per A/V row by
  the rule in its note (the worst night times 1.25 plus the runtime's
  hiccup, rounded up to two significant figures; a lag's ceiling is the worst
  night plus a quarter of its size plus one 20 ms bucket). Budget the audio
  keys the tone rows budget plus every `video_*` key but `video_skew_ms`,
  which reports. Then pass `--enforce` to the step and drop "reporting only"
  from the README's A/V section.
- Audio is sent first, so it should play through video's congestion; in
  `"auto"` delay the shared target is the deepest track's, so late video
  raises audio latency too, which is expected, not a failure. Since
  2026-11-13 audio trails the clock by at most its 200 ms `stretch`
  threshold and snaps onto it past that (`doc/concept/audio-jitter.md`), so
  these rows budget the audio it skips rather than forbid it.
- A ceiling that only a player or relay fix would make useful (the downgrade
  and upgrade times [moq-dev/moq#11008](https://github.com/moq-dev/moq/pull/11008)
  measured are seconds) is
  budgeted as measured; the fix lowers it in its own PR.
- Folded in: the native `pulse` rows become enforced. No native row voided
  on the nine scheduled nights from 2026-11-27 to 2026-12-06, after
  [moq-dev/moq#7138](https://github.com/moq-dev/moq/pull/7138) capped the
  private PulseAudio null sink's blocks (`norewinds=1` in `test/lib/pulse.py`),
  the likely cause of the two-second device stall that voided about one AAC
  native row in seven. What still keeps them report-only is below; fix it at
  its cause rather than loosening a ceiling or the void rule to get green.
- Budgets come from scheduled runs by the rule in `budgets.json`'s note, not a
  developer machine. The native `pulse` ceilings there were re-measured from
  seven nightlies on 2026-12-06; before enforcing them, native congestion's
  A/V lag p95 and native Opus step's return to the clock must hold on every run.
- Priorities are signed since
  [moq-dev/moq#6142](https://github.com/moq-dev/moq/pull/6142); assert on
  behavior, not on the 80 and 60 constants.

Public API: none. Wire: none.

## Waiting

- moq-dev/moq: seven scheduled runs on `main` with the `A/V under bufferbloat` step of the `Audio quality` job, each keeping its `audio-quality-run` artifact (check `gh run list --branch main --event schedule --limit 100` for `nightly.yml`'s runs titled `Nightly (weekly)` and the retired `weekly.yml`'s, and count retained pre-split runs from `nightly.yml` too). Leave out runs from between [#12313](https://github.com/moq-dev/moq/pull/12313) and the fix for [#12820](https://github.com/moq-dev/moq/issues/12820): they report `0` switches and no downgrade or upgrade time.

## Related

- [Drop Chrome's relay bandwidth estimate promptly under congestion](/quest/0.22.0/chrome-slow-quality-drop.md) - lowers the measured downgrade time in its own PR; these budgets don't wait for it
- [Probe up to a target bitrate](/quest/parked/probe/README.md) - lets an app-limited estimate rise, which the top-rung upgrade time measures
