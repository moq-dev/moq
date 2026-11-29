# [M] A paced export survives a source that falls behind its own timeline

## Goal

An export paced by `moq-mux`'s jitter clock (`rs/moq-mux/src/jitter.rs`:
TS, FLV, and MKV) handles a source that pauses and resumes where it
stopped. Every later frame then arrives a constant lag behind its slot. The
export never keeps running while dropping every frame as late, and it never
fails on a one-off step it can absorb. Concretely: `moq export ts
--passthrough --delay 2s` fed a clip with a 1 s or 2.5 s pause, whether the
export has run 7.5 s or 120 s, carries the rest of the clip and doesn't
report a drift error. A lag that resync can't explain fails the export
loudly, so a supervisor restarts it. Out of scope: TS pacing and the PCR
grid, which [ts-export-pace](/quest/m3/ts-export-pace.md) owns.

## Plan

Decided 2026-11-28 (maintainer, `/quest-import` of
[moq-dev/moq#9787](https://github.com/moq-dev/moq/issues/9787)):

- ✅ Resync on a proven lag step, and fail loudly on any gap left after it
  (rejected: fail only). A supervisor would otherwise restart the export on
  every playout pause or stalled feed.
- ✅ Detect the step only, with no minimum fit span before a drift verdict
  (rejected: also a minimum span). A minimum span would delay failing on a
  source that really drifts, and once the step is caught, late frames no
  longer steer the old clock.
- m3: a bug in shipped code that a named user hit.

What the code does today, confirmed by reading it (the reproducer was not
run):

- `jumps` opens a new clock generation only for a forward step (a frame
  arrives more than a delay early) or a backward step (decode time goes
  backwards). A pause-and-resume has a positive decode step and arrives
  about P late. That makes `ahead` negative, so neither branch fires and the
  frames stay on the old clock.
- `push` calls `steer` before `queue`, so each late frame adds a floor about
  P lower. Decode time doesn't advance during the pause, so the step shows
  up as a cliff between neighbouring floors.
- **Young export:** `envelope` takes the slope of the hull edge containing
  the mean x. With only a few floors before the step, that slope is P over a
  few seconds, which matches the issue's -237k ppm. `lost` then passes
  -delay/2 and `steer` fails. The comment above `MAX_DRIFT` ("early on, one
  past it ... reads as the rate") accepts this behaviour, and needs
  rewriting.
- **Mature export:** with 120 s of flat floors the fit keeps the true rate.
  `steer`'s failure check runs only while that rate is out of tolerance
  (`MAX_DRIFT`), and then counts only loss in the rate's own direction
  (`lost * slow.signum()`). A source within 30 ppm never reaches the check.
  A source running fast past it (the fixture paces 100 to 200 ppm off) has a
  negative `slow`, so a lag counts as gain and never fails. Either way, each
  frame is `Push::Late` until the clock pulls the gap back at 30 ppm, which
  takes hours. The only sign is a log line per frame from
  `container/ts/release.rs`.

Guidance:

- Add a third branch to `jumps`, mirroring the forward one. A frame whose
  arrival lags its decode step by more than delay/2 plus what the allowed
  drift explains opens a new generation, whether or not it is late. A 1 s
  pause under a 2 s delay leaves every frame on time, but it must still
  count as a step, or the fit reads the cliff as a rate. The existing `hold`
  and `acquired` machinery then re-anchors on the newest frame, `--delay`
  behind it. In passthrough the output keeps the source's own PCR, so it
  pauses where the source did and continues. A lag under that threshold is
  absorbed by the slack and steered off as today.
- Move the failure check in `steer` outside the out-of-tolerance gate, and
  have it count the whole gap, in either direction, once it passes delay/2.
  Then no lag, whatever the fit says, can leave the export silently
  dropping. Since step detection fires first at that threshold, the check
  sees only a gap that resync couldn't explain.
- Both changes run in `push`/`steer` as frames arrive. Neither needs a
  timer or watchdog.

Verify with the mock-clock `drift` harness in `jitter.rs`:

- Replay a pause of 1 s and of 2.5 s, after 7.5 s and after 120 s, against a
  2 s delay. Expect no `Drift` error and no permanent `Late`.
- Add one case where the gap is left over after resync and the export fails.
- Second, independent check: run the reporter's `xc-input-pause.sh` (read it
  before running it) on all four rows, and confirm the output after the
  pause is byte-identical.

## Closes

- [#9787](https://github.com/moq-dev/moq/issues/9787) - the export drops every object after a lag step, and a young export fails on one

## Related

- [TS export pacing](/quest/m3/ts-export-pace.md) - changes the same release path; expect merge conflicts only
