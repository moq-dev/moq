# [S] Keep Chromium media replacement measurable through source holds

## Goal

The Chromium `replacement` case in `just test media` reliably measures the new publisher's tone on shared Linux hosts without relaxing tone, sync, or replacement deadlines and without adding retries.

Non-goals: loosening tone/sync/replacement assertions or timeouts, retrying failed media cells, or changing public API or wire behavior.

## Plan

Imported 2026-12-15 from [moq-dev/moq#12026](https://github.com/moq-dev/moq/issues/12026).

Observed failure: a Linux run for [moq-dev/moq#11914](https://github.com/moq-dev/moq/pull/11914) failed `replacement moq-lite-06` with tone in 59 of 66 samples. The publisher fixture reported 581 ms without capture and 602 ms without encoder output at the same instant, while the publisher page saw a 495 ms animation frame with no script attributed and the player tab saw a 662 ms animation frame. The failure occurred during broadcast replacement, before the audio format and rendition cases.

Approach:

1. **Reproduce on `main` vs PR #11914**: run `just test media --media-cases replacement` on `main` and inspect the source-hold and long-animation-frame logs. Determine whether the simultaneous ~500-660 ms stall across both tabs reproduces on `main` or only under [moq-dev/moq#11914](https://github.com/moq-dev/moq/pull/11914) (if unproducible on `main` and traced to a resolved or PR-only cause, document the evidence and delete this quest per `test-flakes` / `interop-green` rules).
2. **Isolate the bottleneck**: trace audio worklet production, main-thread delivery, and encoding alongside the player's long animation frames. Distinguish host CPU scheduling contention (competing build/test processes on a shared Linux host) from blocking work inside the audio worklet, encoder, or browser harness. Reproduce deterministically by delaying the affected stage in the fixture (never by loading host CPU).
3. **Fix the measured cause**: fix the browser/audio pipeline bottleneck if in-page, or isolate the real-time browser run from competing work if host scheduling explains the simultaneous unattributed holds across both tabs.
4. **Verify**: confirm `just test media --media-cases replacement` and negative controls pass reliably without retries or relaxed bounds.

Public API: none. Wire: none.

## Hosts

- linux - reproduces on shared Linux Chromium runs of `just test media`

## Closes

- [#12026](https://github.com/moq-dev/moq/issues/12026)
