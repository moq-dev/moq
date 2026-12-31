# [M] Fix js/watch caption wedge & video queue cap, Resampler crash, Signal flush, and js/publish encoder bugs

## Goal

Fix the verified runtime, resource-leak, DoS-bound, and state-machine bugs across `js/{watch,publish,browser,signals,room}` ahead of `0.23.0`:

1. **`js/watch` caption renderer rerun wedge, unbounded tasks, and error-variant branching (`js/watch/src/text/renderer.ts:448-512`):**
   - Register `effect.cleanup(() => group.close())` and bound concurrent open caption group tasks (or share a bounded group reader) so switching/disabling captions never wedges `Effect.#run()`, a peer opening unfinished groups cannot OOM the tab, and control flow does not branch on `NetError.Stream | NetError.Dropped` (`AGENTS.md`).
2. **`js/watch` unbounded live video `#queue` & synchronous `configure()` fallback (`js/watch/src/video/decoder.ts:741, 1212, 1278-1357, 1599-1657`):**
   - Bound `this.#queue` (frames/bytes) in live playback when the decoder is parked/saturated without new keyframes so a violating publisher cannot OOM the browser.
   - Classify synchronous `VideoDecoder.configure()` throws as `{ kind: "codec", error }` so automatic rendition fallback runs instead of fatally failing the player.
   - Close `VideoFrame` safely if `Duration.micros(frame.timestamp)` throws in `VideoDecoder.output` (`decoder.ts:1212`).
3. **`js/browser` `Resampler.push()` negative-duration crash & WebGPU `0x0` guard (`js/browser/src/resampler.ts:144-153`, `video/{webgpu,presentation,renderer}.ts`):**
   - Clamp negative lookahead-adjusted timestamps to `>= 0` in `Resampler.push()` so valid early/short resampled streams (e.g. 44.1 kHz -> 48 kHz starting at `t = 0`) never throw `RangeError` and kill audio decode/encode.
   - Skip rendering cleanly on `0x0` canvases (avoiding `NaN` uniforms) and wrap `surface.draw()` in `Renderer.#runRender` (`renderer.ts:217`) so transient device-loss races recover instead of throwing uncaught.
4. **`js/signals` `Signal.#flush()` live `Set` iteration bug (`js/signals/src/index.ts:232-241`):**
   - Snapshot `#subscribers` (matching `#changed` at line 230) while checking live membership on each entry so a `subscribe()` callback registered during `#flush()` is not spuriously invoked with a prior/stale value.
5. **`js/publish` encoder error handling, codec flip-flop stall, `<moq-publish>` canvas loop, and Firefox capture (`js/publish/src/{video/encoder,audio/encoder,audio/capture,video/processor,element}.ts`):**
   - Wrap `producer.encode()` / `cut()` inside WebCodecs `output` callbacks (`video/encoder.ts:611`, `audio/encoder.ts:1171, 1205, 1213, 1218`) in `try/catch`, routing failures to `#abort()` / `settle()` so encoders never silently wedge or strand drain promises.
   - Fix the permanent `retiring = true` latch (`video/encoder.ts:636-643, 710`) when the reported codec string flip-flops back to the active track's codec before `Broadcast` rotates tracks.
   - Bound `<moq-publish>`'s `InvalidStateError` `<canvas>` replacement loop (`element.ts:472-476`, matching `<moq-watch>`'s `MAX_CANVAS_SWAPS = 3` in [watch-unattended-recovery.md](/quest/0.22.0/watch-unattended-recovery.md), ideally via a shared helper in `@moq/browser/video`).
   - Fix `AudioData` leaks on negative timestamps (`audio/capture.ts:595-602`) and orphaned `reader.read()` promises on `publish()` throw (`audio/capture.ts:427-446`), and guard `new VideoFrame(video)` + `controller.close()` in Firefox `videoProcessor` (`video/processor.ts:378-381, 413-427`).
6. **`js/watch` `skim.ts` & `Audio.Emitter` + `js/room` teardown/bounds:**
   - Close `codec.output` on reopen/detached late Firefox callbacks and `group.close()` in `finally` (`js/watch/src/video/skim.ts:199-254`).
   - Anchor `Audio.Emitter` ramps with `setValueAtTime(param.value, currentTime)` on first use, disconnect `gain` in `effect.cleanup`, and guard non-finite `volume` (`js/watch/src/audio/emitter.ts:78-149`).
   - Check `effect.abort.aborted` after `effect.race([consumer.latest()])` in `js/room/src/metadata.ts:360-366`, and enforce a documented upper bound on remote participants in `js/room/src/roster.ts:122-140`.

Non-goals: rewriting `js/publish/src/audio/encoder.ts` into a sans-IO state machine (tracked in [js-publish-audio-encoder-sansio.md](/quest/0.23.x/js-publish-audio-encoder-sansio.md)); `#15085` camera switch timestamp clamping (tracked in [publish-camera-switch-timestamp.md](/quest/0.22.0/publish-camera-switch-timestamp.md)); `#15021` `<moq-watch>` recovery (tracked in [watch-unattended-recovery.md](/quest/0.22.0/watch-unattended-recovery.md)).

## Plan

Decided 2026-12-31 (maintainer, `/quest-plan` bug-hunt audit): ✅ fix these verified browser/TS bugs in `0.22.0` ahead of `0.23.0`.

### Steps

1. **`js/signals` & `js/browser`:**
   - Snapshot `this.#subscribers` in `Signal.#flush()` (skipping entries removed mid-flush); add re-entrant `subscribe()`-during-flush and stale-value tests.
   - Clamp lookahead-adjusted timestamps to `>= 0` in `Resampler.push()`, and guard `0x0` canvas + `surface.draw()` in `@moq/browser/video`; add deterministic 44.1 kHz -> 48 kHz `t = 0` short-chunk test and `0x0`/device-loss render test.
2. **`js/watch`:**
   - Rewrite `text/renderer.ts:448-512` to bound open caption groups, close every open `Group.Consumer` on `effect.cleanup`, and stop branching on `NetError` variants; add a caption switch test while a group remains open.
   - Bound `Rendition.#queue` in live mode, tag synchronous `configure()` throws as `kind: "codec"`, close `VideoFrame` on negative timestamp, fix `skim.ts` frame/group leaks, and fix `Audio.Emitter` first-ramp anchoring, `disconnect`, and `Number.isFinite(volume)`; add targeted tests for each.
3. **`js/publish` & `js/room`:**
   - Wrap `producer.encode()` / `cut()` in WebCodecs `output` callbacks with `try/catch`, fix `retiring` flip-flop reset/recovery, cap `<moq-publish>` canvas swaps, fix `audio/capture.ts` `AudioData` leaks and Firefox `video/processor.ts` error/cancel guards.
   - Guard `effect.abort.aborted` in `js/room/src/metadata.ts` and cap `Roster.#slots`; add unit tests for each.
4. **Verify:** Run `just js fast signals`, `just js fast browser`, `just js fast watch`, `just js fast publish`, `just js fast room`, and `just check`.

Public API: none. Wire: none.

## Related

- [Reset transient WebCodecs decoder recovery on healthy playback and bound moq-watch canvas swaps](/quest/0.22.0/watch-unattended-recovery.md) - sibling `<moq-watch>` canvas swap bound
- [Fix reopened or switched camera timestamps wedging js/publish tracks](/quest/0.22.0/publish-camera-switch-timestamp.md) - sibling `js/publish` timestamp bug (`#15085`)
- [Extract sans-IO audio encoder state machine in js/publish](/quest/0.23.x/js-publish-audio-encoder-sansio.md) - structural follow-up in `0.23.x`
