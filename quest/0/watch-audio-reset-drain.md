# [S] Drain queued audio on Watch.Player.reset()

## Goal

`Watch.Player.reset()` (`Watch.Audio.Decoder.reset()`) in `@moq/watch` discards
encoded frames already buffered in the active `Container.Consumer` and any
queued WebCodecs `AudioDecoder` / `Order` state alongside the render ring so
interrupting a buffered utterance stops the cancelled tail immediately and
starts a subsequent utterance promptly, while ordinary declared pauses still
preserve prior audio.

Public API: none (signature unchanged; behavior clarified so `reset()` flushes
all already-received/queued audio for barge-in/interruption rather than only the
render ring, and docstrings are updated accordingly). Wire: none.

## Plan

### Root cause

- `js/watch/src/player.ts:758-760`: `Player.reset()` calls `this.sync.reset()`
  and `this.audio.reset()`.
- `js/watch/src/audio/decoder.ts:1725-1729`: `Decoder.reset()` currently clears
  only `#decodeBuffered`, `#queued`, and `#ring.peek()?.reset()`.
- The active `Container.Consumer` (`#consume` at
  `js/watch/src/audio/decoder.ts:1376-1476`), the buffered reorder queue
  (`Order` in `#decodeTrack` / `#play` at
  `js/watch/src/audio/decoder.ts:1045,1148-1166`), and any in-flight WebCodecs
  `AudioDecoder` work (`codec.current` at
  `js/watch/src/audio/decoder.ts:1068-1114`) survive intact. Once `Sync.reset()`
  (`js/watch/src/sync.ts:736-745`) clears the timeline reference and re-enters
  `"starting"`, the surviving decode loop continues reading the old encoded
  frames from `Container.Consumer`, decoding them, and refilling the render ring
  with the cancelled utterance.

### Implementation

1. **Establish a reset boundary / audio generation in `Watch.Audio.Decoder`:**
   - Make `Decoder.reset()` invalidate every queued encoded frame, reorder-queue
     entry, in-flight `AudioDecoder` output, and render-ring refill from the
     cancelled utterance: flushing/discarding pending encoded frames held by the
     active `Container.Consumer` (and resetting/re-configuring `AudioDecoder`,
     `Order`, `Terminal`, `attempt.expected`, and `attempt.resample`, or tearing
     down and advancing the generation cleanly).
   - **Settled contract for already-received utterances:** `Player.reset()` takes
     no boundary argument and cannot distinguish unread frames of a cancelled
     utterance from unread frames of a second utterance already buffered in the
     same `Container.Consumer`. Therefore `reset()` **drops every frame already
     received/buffered at reset time** (render ring, `AudioDecoder`, `Order`,
     and `Container.Consumer`) and re-anchors on the first frame arriving after
     `reset()`. Ordinary back-to-back utterances that should both play do not
     call `reset()`; they use declared ends (`read.kind === "end"`), which
     preserve prior audio.
   - Update the docstrings and docs to match this settled contract instead of
     telling apps to call `reset()` between ordinary utterances that may already
     be buffered: `js/watch/src/element.ts:937,971-974`,
     `js/watch/src/sync.ts:1402-1406`, `js/watch/src/audio/decoder.ts:1721-1724`,
     and `doc/lib/js/watch.md:252`.
   - Revisit `js/watch/src/audio/buffer.test.ts:539-548`
     (`"keeps what is queued across a reset"`): update or replace that test and
     `Backpressure.reset()` so the gate does not retain a stale queued
     high-water mark from discarded encoded frames across a reset (or document
     its scope if `Backpressure.reset()` is only used on internal ring-only
     resets).
   - Keep internal ring-clear callers inside `#runDecoder` / `#runEnabled`
     (`js/watch/src/audio/decoder.ts:729,820,853,865,870`) cleanly separated so
     internal seek/republish/stop paths do not loop or double-teardown.
   - Ensure a reset on an open track where the publisher writes nothing more
     after a burst cannot replay the cancelled burst's cached groups (neither
     from a surviving `Container.Consumer` nor from a fresh subscription
     re-reading already-published groups within `lookahead`), while still
     admitting a subsequent utterance promptly.
   - Guarantee explicit terminal paths across cancel, close, and reopen so no
     consumer, `AudioDecoder`, `codec.wake`, `ring.wait`, or `nextMedia` waiter
     is leaked or stranded.

2. **Preserve ordinary declared-pause semantics:**
   - Keep `#onRead` (`js/watch/src/audio/decoder.ts:1734-1750`), `#apply`
     (`js/watch/src/audio/decoder.ts:1171-1219`), and `#reprime`
     (`js/watch/src/audio/decoder.ts:1222-1244`) intact: `read.kind === "end"`
     and a subsequent codec epoch must still flush and preserve prior buffered
     PCM and the shared timeline.

3. **Verify `Player.reset()` interactions:**
   - Confirm `Sync.reset()` (`js/watch/src/sync.ts:736-745`) and `Video.Decoder`
     (which resets its clock on `Sync.reset()` without its own public
     `reset()`) have no subtle stale-anchor or stalled-startup interaction with
     the audio reset fix. Keep scope crisp with no public API or wire changes.

### Verification

- Add a regression test in `js/watch/src/audio/decoder.test.ts` (and/or
  `js/watch/src/player.test.ts` if appropriate) with a negative control verified
  to fail on unpatched `main`:
  - Subscribe in buffered mode (`delay: 80ms`, `lookahead: 30s`) and publish a
    burst of 100 × 20 ms encoded Opus frames (`0..1980 ms`), keeping the track
    open with no further writes.
  - Once playback has started and encoded audio is still buffered ahead of the
    render ring, call `Player.reset()` / `Decoder.reset()`.
  - Assert silence through the cancelled tail (zero old frames decoded or
    written to the ring after reset, and `out.buffered` / `#queued` cleared).
  - Publish a distinct second utterance/tone and assert it starts playing
    promptly with no leaked consumer or stranded waiters.
  - Assert ordinary declared pauses (`read.kind === "end"` followed by a new
    group) still preserve prior buffered audio unchanged.
- Run `js/watch` unit tests and `just ci origin/main`.

## Related

- [Issue #15225](https://github.com/moq-dev/moq/issues/15225) - `@moq/watch`
  0.22.1 plays queued Opus after `Player.reset()` interrupts a buffered
  utterance (closed by the 0.22 release port quest)
- [Port Watch.Audio.Decoder.reset() drain fix to 0.22 release](/quest/0.22.0/release/port-watch-audio-reset.md) -
  backports this fix onto `release` for `@moq/watch` `0.22.2`
- [Validate paired Pipecat 0.22.x end-to-end in headless Chromium](/quest/0.22.0/release/pipecat/e2e-validation.md) -
  blocked on barge-in until this fix ships in `0.22.2`
