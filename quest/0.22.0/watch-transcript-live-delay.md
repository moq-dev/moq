# [S] Decouple live transcript subscription max delay from shared A/V playout delay

## Goal

Live `transcript` subscriptions in `@moq/watch` receive late speech-recognition revisions within the transcript lag allowance under automatic delay without adding latency to audio or video playout, pinned by a regression test.

## Plan

Imported 2026-12-17 from [moq-dev/moq#12390](https://github.com/moq-dev/moq/issues/12390).

Decided 2026-12-17 (maintainer, /quest-import): ✅ Decouple `@moq/watch` live `transcript` subscription's `max` allowance from shared low-latency A/V `maxDelay` (using `config.delay ?? DEFAULT_DELAY_MS` for `max` while keeping `min` at `sync.out.maxDelay` so A/V latency stays low) (rejected: requiring publisher catalog `delay` that delays A/V).

In `js/watch/src/text/renderer.ts`, live text subscriptions build `delay` from `sync.out.maxDelay` as `{ min: max, max }`. Under automatic low-latency A/V delay (~42 ms), late speech-recognition revisions arriving a few hundred milliseconds behind audio are skipped before `TranscriptOverlay.ingest` ever sees them, even though `js/watch/src/text/transcript.ts` already allows `DEFAULT_DELAY_MS` (3,000 ms) once a revision arrives.

Guidance:

- For `config.format === "transcript"` live subscriptions in `js/watch/src/text/renderer.ts`, keep `min` at `sync.out.maxDelay` and derive `max` as at least `config.delay ?? DEFAULT_DELAY_MS` (clamped `>= min`, reacting to catalog `delay` updates and sharing the `DEFAULT_DELAY_MS` constant with `js/watch/src/text/transcript.ts`), leaving A/V and non-transcript text tracks unchanged.
- Add a regression test in `js/watch/src/` verifying that a live transcript track whose groups arrive hundreds of milliseconds behind audio renders revisions under automatic low A/V delay without increasing A/V playout delay.

Public API: none. Wire: none.

## Closes

- [#12390](https://github.com/moq-dev/moq/issues/12390)
