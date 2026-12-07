# [M] Enforce the A/V bufferbloat budgets and the native pulse rows

## Goal

The nightly `A/V under bufferbloat` step (`just test audio-quality --av`, audio
beside a three-rung video ladder through the `av-bloat` and `av-staircase`
shaper profiles) runs under `--enforce`, against budgets measured from
Nightly baselines, not guessed: audio's underrun, skip, and trim ceilings,
and video's freeze count and longest freeze, recovery after the rate comes
back, downgrade and top-rung upgrade time, and rung switches per rate step.
It also enforces the native `pulse` audio-quality rows once their
intermittent stall is root-caused.

## Plan

Decided 2026-12-04 (maintainer, `/quest-plan` on proving MoQ works): ✅ moved from `m4` to `m3` and expanded from audio-only gating to also gate live video freeze/recovery metrics (inter-frame gaps past `2 * frame_interval`, max freeze duration, and recovery time after congestion clears) and a multi-rung ABR bandwidth-staircase row (downgrade speed below stall bound, bounded rung oscillation per step, audio continuity throughout, and top-rung recovery when bandwidth returns), with ceilings calibrated from Nightly baselines rather than arbitrary constants (rejected: keeping video freezes and ABR ungated; relying solely on existing audio-quality and offline VMAF). Complements the fast deterministic PR-gate replays in [watch-av-replay-gate](/quest/m3/watch-av-replay-gate.md).

The rows, their metrics (`test/audio-quality/clients/js/src/video.ts`), and
the report-only nightly step exist. What remains:

- Once seven scheduled Nightly runs on `main` carry the step, download their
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
- Folded in: the native `pulse` rows become enforced. They report only
  because an intermittent two-second device stall voids about one AAC native
  row in seven (see `test/audio-quality/README.md`). Reproduce and fix that
  stall at its cause; do not loosen the void rule to get green.
  Start by re-measuring: [moq-dev/moq#7138](https://github.com/moq-dev/moq/pull/7138)
  found that the private PulseAudio null sink processed audio in 2-second
  blocks and capped them at 50 ms (`norewinds=1` in `test/lib/pulse.py`), which
  is likely this stall. If the rows stop voiding, enforce them.
- Budgets come from nightly runs by the rule in `budgets.json`'s note, not a
  developer machine. The native `pulse` ceilings there are provisional
  developer-host numbers; re-measure them from nightlies before enforcing.
- Priorities are signed since
  [moq-dev/moq#6142](https://github.com/moq-dev/moq/pull/6142); assert on
  behavior, not on the 80 and 60 constants.

Public API: none. Wire: none.

## Waiting

- moq-dev/moq: seven scheduled Nightly runs on `main` with the `A/V under bufferbloat` step of the `Audio quality` job, each keeping its `audio-quality-run` artifact (check with `gh run list --workflow nightly.yml --branch main --event schedule`)

## Related

- [Deterministic A/V, ABR, and failover UX replay gate in just ci](/quest/m3/watch-av-replay-gate.md) - fast deterministic PR-gate replays of the same video, ABR, and failover UX metrics
- [Probe up to a target bitrate](/quest/m3/probe/README.md) - lets an app-limited estimate rise, which the top-rung upgrade time measures
- [ViSQOL grading](/quest/m5/audio-visqol.md) - adds a quality score to the same harness
