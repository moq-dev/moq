# [L] Audio outlives video under bufferbloat

## Goal

A nightly test sends audio and video together through a bufferbloated link
and proves audio holds up better than video: audio stays within its underrun
and skip budgets while video may freeze, skip, or lag audio. Today no test
publishes both through the shaper, and the audio-quality profiles leave rate
limits off.

## Plan

Decided in planning (2026-10-20):

- Behavior asserted is audio continuity. Audio is sent first (players subscribe to audio at a higher priority than video) and its
  ring plays through a video stall. In `"auto"` delay the shared target is
  the deepest track's, so late video raises audio latency too; that is expected, not a failure. Making
  audio latency independent of video would be a player change, not this
  quest.
- Extend `test/audio-quality` rather than routing media QA through the
  shaper: add rows whose publisher sends the media QA pattern (frame counter
  plus stepped tone), and reuse the tap worklet, budgets, captures, and
  replays. Add media QA's sync probe to report each rendered frame's gap to
  audio. Video freezes, skips, and lag are reported, not gated: the point is
  that audio does not pay for them. Since 2026-11-05 the shared clock never
  follows audio, so congested video lags it by design, and steady-state lip
  sync belongs to the audio ring's time stretch. Since 2026-11-13 audio
  trails the clock by at most its 200 ms `stretch` threshold and snaps onto
  it past that (`doc/concept/audio-jitter.md`), so these
  rows gate how soon audio is back on the clock and its underruns, and budget
  the audio it skips rather than forbid it.
- Folded in: the native `pulse` rows become enforced. No native row voided
  on the nine scheduled nights from 2026-11-27 to 2026-12-06, after
  [moq-dev/moq#7138](https://github.com/moq-dev/moq/pull/7138) capped the
  private PulseAudio null sink's blocks (`norewinds=1` in `test/lib/pulse.py`),
  the likely cause of the two-second device stall that voided about one AAC
  native row in seven. What still keeps them report-only is in the
  recommendations below; fix those at their cause rather than loosening a
  ceiling or the void rule to get green.

Recommendations:

- Impair per the repo rule: `moq-shaper --rate` below the combined bitrate but
  above audio's, behind a deep but finite `--queue` whose overflow drops.
  Random loss is not the gate.
- Prefer the Rust ffmpeg pattern publisher media QA uses
  (`test/interop/clients/js/src/native.ts`, run by `run_native_media` in
  `test/interop/interop.sh`); the browser fixture publisher works otherwise.
- Budgets come from nightly runs by the rule in `budgets.json`'s note, not a
  developer machine. The native `pulse` ceilings there were re-measured from
  seven nightlies on 2026-12-06; before enforcing them, native congestion's
  A/V lag p95 and native Opus step's return to the clock must hold on every night.
- Priorities are signed since
  [moq-dev/moq#6142](https://github.com/moq-dev/moq/pull/6142); assert on
  behavior, not on the 80 and 60 constants.
- Update the harness README's "Not covered" list, which names video.

Public API: none. Wire: none.

## Related

- [ViSQOL grading](/quest/m5/audio-visqol.md) - adds a quality score to the same harness
