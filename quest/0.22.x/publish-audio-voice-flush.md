# [S] Flush pending audio frames at voice turn end in @moq/publish

## Goal

A `@moq/publish` audio publisher can cleanly end/flush a voice turn and await
confirmation that its last audio frames (including any partial framer tail and
queued codec output) were encoded, written to the track, and had their open
group/epoch boundary closed without requiring callers to pad trailing silence.
Non-goals: Node/Bun headless audio support (tracked in
[`/quest/0.23/agent/js.md`](/quest/0.23/agent/js.md)), public played-audio PCM
output taps (tracked in
[`/quest/0.24/browser-wasm-aec.md`](/quest/0.24/browser-wasm-aec.md)), or
exposing codec implementation backend names (dropped because WebCodecs does not
report which implementation ran).

## Plan

Decided 2026-12-24 (maintainer, `/quest-import` of
[#13805](https://github.com/moq-dev/moq/issues/13805)): ✅ split `#13805` four
ways: add an additive voice turn-end flush API to `@moq/publish` in `0.22.x`,
fold Node/Bun headless audio support into
[`/quest/0.23/agent/js.md`](/quest/0.23/agent/js.md), fold the public
played-audio PCM output tap into
[`/quest/0.24/browser-wasm-aec.md`](/quest/0.24/browser-wasm-aec.md), and drop
codec backend name stats (WebCodecs does not expose which codec implementation
ran) (rejected: keeping `@moq/publish`/`@moq/watch` browser-only without
Node/Bun support in the agent quest, or creating a standalone headless audio
package).

Design notes:

- **Current gap (`js/publish/src/audio/encoder.ts`):** `Encoder` already has an
  internal `pipeline.flush()` barrier and an `effect.cleanup` handler around
  `:1150` that drains `encoder.flush()` only when a track is already in
  `closing` ("Closing the codec drops what it owes, so a closing track gets
  that first"). Toggling `muted` or `enabled` drops any buffered partial frame
  in `Framer` (`js/publish/src/audio/framer.ts`), resets the resampler/framer,
  and schedules an unawaited `cut()` / `pause()`, leaving voice publishers with
  no way to flush the final turn tail or await delivery before ending a turn
  without padding trailing silence into capture.
- **Additive `0.22.x` API:** add `flush(): Promise<void>` on `Audio.Encoder`
  (`js/publish/src/audio/encoder.ts`), preserving all existing constructors,
  signals, and behavior (`version.json` `phase = "additive"`).

Implementation steps:

1. **Drain queued capture, partial tail, lookahead, and codec frames:** when `encoder.flush()` is called on an active pipeline, first drain/wait until `#runCapture` (`encoder.ts:464-496`) has consumed any audio frames already delivered ahead of the encoder (in `Capture`'s `planar()` transform and `Distributor` fanout queue at `capture.ts:41,186`) before `flush()` was called. Then drain any buffered partial frame from the resampler (`pending` lookahead) and `Framer`, zero-padding the final incomplete codec frame plus enough trailing silence to cover the codec's measured priming lookahead (the OpusHead `pre-skip` at 48 kHz for Opus, and `shift` for AAC; note `shift` in `js/publish/src/audio/encoder.ts:1265-1266,1611-1615,1744-1758` covers AAC only and is `Duration.ZERO` for Opus) and resampler lookahead. Count those priming-flush inputs in `owed` so the output callback (`encoder.ts:1088`) does not discard the chunks carrying the final real samples, submit any retained frames due for the active track, and mark the turn-end cut so the open group closes immediately on the relay once its final owed chunk is emitted. Resume the timeline cleanly after the padded tail (cutting at the real audio end or trimming/clamping the padded overlap so `sink.floor` at `encoder.ts:1109` does not discard the first real frame of continuous capture after `flush()`).
2. **Await codec drain without tearing down the rendition:** flush the underlying `AudioEncoder` (and await any in-flight `pending` AAC drain queue) until every chunk owed for inputs delivered before `flush()` has been written to `live.producer` and the group boundary settled. Keep the rendition and track alive so a subsequent voice turn continues cleanly on the same encoder (restarting the codec via `restart()` when AAC or libav rejects post-flush `encode()` calls). Queue any audio frames captured while `flushing` is true and feed them to the same pipeline in order once the flush settles (rather than stranding them in `#pending` at `encoder.ts:492-505`, which only replays on pipeline rebuild).
3. **Edge cases and lifecycle safety:**
   - When idle/on-demand (attached with no subscriber yet, retaining captured audio in `Backlog` at `encoder.ts:1319-1332`), push the padded partial tail into `Backlog` and mark `breakPending` if retained so the turn's tail and break are preserved for a subscriber arriving within both the configured `maxAge` retention window and its requested replay range (`#budget` via `replayBudget(subscription)` at `encoder.ts:671,1373`; documenting that resolving in this state means the tail was handed off to `Backlog` subject to retention/expiry and subscriber range, or immediately dropped when `maxAge` is zero, not written to a live track or unconditionally guaranteed to replay). Resolve immediately when unattached, muted, or disabled with no buffered/owed audio.
   - Serialize concurrent `flush()` calls and settle cleanly (never hang) if the pipeline rebuilds, aborts, or `close()` runs mid-flush, respecting `@moq/signals` `Effect` cancellation.
4. **Verification:** add deterministic unit tests in `js/publish/src/audio/` covering:
   - Mid-turn `flush()` with partial `Framer` samples plus queued encoder output, and enqueueing a final `SampleSource` block immediately before `flush()` (without yielding), decoding the emitted chunks to assert the last real sample (including when an Opus turn ends on or near a 20 ms frame boundary) is decodable and the closed group is written before `flush()` resolves, without caller-padded silence.
   - Starting a second voice turn after `flush()` on both Opus and AAC, including continuous capture across a `flush()` (asserting no onset frame is clipped by `sink.floor`) and frames arriving mid-flush (asserting they are delivered in order rather than stranded).
   - Calling `flush()` while idle/on-demand (asserting the padded tail and `breakPending` replay when a history subscription covers the retained tail before `maxAge` expires, and that `flush()` still resolves cleanly without replaying stale or out-of-range audio when `maxAge` is zero, a subscriber arrives after expiry, or a live subscription requests a shorter range), as well as while unattached, muted, or disabled.
   - Pipeline rebuild, encoder error, and `close()` racing with an in-flight `flush()`.

Public API: additive `flush(): Promise<void>` method on `@moq/publish`
`Audio.Encoder`. Wire: none.

## Related

- [Implement the @moq/agent TypeScript package](/quest/0.23/agent/js.md) - sibling split from `#13805` (Node/Bun headless audio support)
- [Browser Acoustic Echo Cancellation via wasm32 Sonora AEC3 AudioWorklet](/quest/0.24/browser-wasm-aec.md) - sibling split and `## Closes` owner for `#13805` (public played-audio PCM output tap)
- [#13805](https://github.com/moq-dev/moq/issues/13805) - source issue
