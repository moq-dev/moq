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

The implementation must hold these invariants. The mechanism is the
implementer's choice:

- **A phase step never enters the drift fit as a rate.** A frame that lags
  its decode step by more than ordinary jitter is a suspected step, whether
  or not it is late. Keep it out of the fit while the step is judged.
- **A lag the slack absorbs keeps the old deadlines.** While suspected
  frames still meet their deadlines, keep releasing them on the current
  clock. If arrivals catch up (a stalled path draining its backlog), the
  suspicion clears and the output never paused. If the lag persists, rebase
  the fit's floors by the step, so the clock keeps tracking the source's
  rate from the new offset, without re-anchoring the output.
- **Only a lag past `--delay` resyncs.** Once a frame would be late, open a
  new generation, as `jumps` does for a forward step: the existing `hold`
  and `acquired` machinery re-anchors on the newest frame, `--delay` behind
  it. In passthrough the output keeps the source's own PCR, so it pauses
  where the source did and continues. This is the "proven lag step" the
  maintainer decided to resync on.
- **Fail on sustained drift, or on drops resync can't fix.** These are two
  separate conditions:
  - Keep today's signed rate-based drift failure (`lost * slow.signum()`),
    computed on the fit with phase-step samples excluded. It already handles
    fast and slow sources. A fast source gains lead with its frames arriving
    early, never late, so only this check catches it. Counting the gap in
    both directions would fail a fast source after a pause the buffer
    absorbs. `a_source_past_the_drift_limit_fails` (±40 and ±400 ppm) must
    still fail at all four rates.
  - Separately, fail when frames keep missing their deadlines after a
    resync.

  Then no lag can leave the export silently dropping, real drift still fails
  loudly, and no step the slack absorbs can fail it.
- All of this runs in `push`/`steer` as frames arrive. None of it needs a
  timer or watchdog.

Verify with the mock-clock `drift` harness in `jitter.rs`:

- Replay a pause of 1 s and of 2.5 s, after 7.5 s and after 120 s, against a
  2 s delay. Run each with the source clock at 0 and at ±25 ppm, inside the
  allowed drift. Expect no `Drift` error and no permanent `Late`. The 1 s
  rows keep the output continuous, and the 2.5 s rows pause once and
  continue.
- Replay a 1.1 s stall that then drains 10% faster than the media rate.
  Expect continuous output with no re-anchor.
- Add one case where frames keep missing their deadlines after resync, and
  the export fails.
- Second, independent check: run the reporter's `xc-input-pause.sh` (read it
  before running it) on all four rows, and confirm the output after the
  pause is byte-identical.

## Closes

- [#9787](https://github.com/moq-dev/moq/issues/9787) - the export drops every object after a lag step, and a young export fails on one

## Related

- [TS export pacing](/quest/m3/ts-export-pace.md) - changes the same release path; expect merge conflicts only
