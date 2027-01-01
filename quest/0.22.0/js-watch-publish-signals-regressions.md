# [M] Fix browser watch, publish, renderer, and signals regressions

## Goal

Fix the verified state-machine regressions and cross-language parity gaps introduced across `#15124`, `#15125`, `#15108`, `#15100`, and `#15071` in `js/browser`, `js/watch`, `js/publish`, and `js/signals`, with deterministic tests failing without each fix:

1. **`<moq-watch>` canvas swap loop & WebCodecs recovery reset (`#15124`):**
   - `js/browser/src/video/renderer.ts:249-252`: gate `canvasHealthy(canvas)` on `if (frame)` so initial empty `draw(undefined)` clears cannot reset `CANVAS_SWAPS` to `0` before a real `VideoFrame` renders (which currently defeats `MAX_CANVAS_SWAPS = 3`).
   - `js/watch/src/video/decoder.ts:1221-1226` & `js/watch/src/audio/decoder.ts:1054-1059`: require sustained healthy playback (not just 2 frames separated by a 5s pause/stall/silence) before clearing `#restarted` / `codec.restarted`, and clear audio `recoveredAt` on `#reprime()`.
2. **`js/publish` camera switch / reopen opening keyframe drop (`#15125`):**
   - `js/publish/src/video/encoder.ts:730-815, 872`: reset `lastEncoded` when a new `fanout` starts so frame-rate pacing (`frame.timestamp - lastEncoded < minGap / 2`) does not drop the new camera's opening keyframe (which `normalize()` places 1 µs after the previous `lastEncoded`) whenever `config.frameRate` is configured.
   - Compute the mapped timestamp first and use it for all checks (`overrun.drain`, `quantizer.control.admit`, frame-rate pacing), deferring only the `new VideoFrame(input, { timestamp })` clone and `timeline.last` mutation past the early drop checks (`retiring`, `held`, `encoder.state !== "configured"`, `encodeQueueSize > 0`, pacing) so dropped frames neither mutate `timeline.last` nor allocate/close cloned `VideoFrame` wrappers.
   - Avoid fractional float truncation in `(Number(largest) * 1_000_000) / scale` (`encoder.ts:749`), update `timeline.last` when emitting the disable `black()` frame (`encoder.ts:872`), and handle in-place camera timestamp resets without replacing `fanout`.
3. **`js/watch` video queue cap false-hole, memory ceiling, & O(N²) drain (`#15108`):**
   - `js/watch/src/video/decoder.ts:1495-1564`: return early in `#boundQueue()` when `keyframe === 0 && !truncated` (0 frames evicted) instead of setting `#holed = true; #recovery.gap()`, which currently severs `#buffered` and drops valid open-GOP leading B-frames.
   - Reduce the `300–600 MiB` per-decoder queue ceiling (`decoder.ts:39-48`, `QUEUE_FPS = 120`, `QUEUE_HEADROOM = 10s`, `QUEUE_BYTES_PER_FRAME = 256 KiB`) to a grounded browser-safe bound (multi-tile / mobile Safari safe), bound non-keyframe delta queues even when `#queueKeyframes === 0`, and replace `this.#queue.shift()` (`decoder.ts:1564`) with an O(1) head-indexed / ring dequeue.
   - Remove the unreachable dead guard `if (groups.size >= MAX_OPEN_GROUPS) continue;` at `js/watch/src/text/renderer.ts:497`.
4. **`js/watch` rendition-switch duplicate timestamp parity (`#15100`):**
   - `js/watch/src/video/decoder.ts:285-289`: use `timestamp.le(picture.timestamp)` instead of strict `lt` in `#behind()` so rendition promotion at an equal handoff timestamp never emits a duplicate timestamp (matching Rust `rs/moq-watch/src/video/frames.rs:113-135`).
5. **`js/signals` stale `#seen*` & `Derived` suppression (`#15071` + `#15108`):**
   - `js/signals/src/index.ts:288-317`: remove `fn` from `#seenSubscribers` / `#seenChanged` on unsubscribe so disposing and re-subscribing the same callback within one microtask batch cannot skip a real change or fire spuriously.
   - `js/signals/src/index.ts:952-955, 1445-1467`: propagate `#15071`'s `readers` suppression through `Derived` so `effect.get(derived)` does not rerun for a value it already read mid-batch.
   - Remove the unreachable `if (this.#initial.has(fn)) continue;` dead code at `js/signals/src/index.ts:236`.

Non-goals: changing `@moq/watch`, `@moq/publish`, or `@moq/signals` public TypeScript APIs or wire formats.

## Plan

Decided 2027-01-01 (maintainer, 24h PR audit `/quest-plan`): ✅ bundle these concrete browser `js/` regressions into one focused `0.22.0` quest so each fix gets clean negative-control unit tests (rejected: splitting minor parity gaps out to `0.23.x`).

### Steps

1. **`js/browser` & `js/watch` recovery/canvas:** Gate `canvasHealthy(canvas)` on `if (frame)` in `renderer.ts:251`; track sustained frame/audio progress (e.g., frame count + elapsed media/playout time, cleared on `#reprime()`) before resetting transient decoder restart budgets; add failing-without-fix tests in `js/browser` and `js/watch/src/element.test.ts` / decoder tests.
2. **`js/publish`:** Clear `lastEncoded` on new `fanout`, compute the mapped timestamp up front for `overrun.drain` / `quantizer.control.admit` / pacing while deferring only `VideoFrame` cloning and `timeline.last` updates past drop checks, use integer rounding for `floor`, update `timeline.last` on `black()`, and add a camera-switch test with `frameRate: 30` proving the first keyframe is encoded and subsequent frames are not dropped.
3. **`js/watch` video queue & rendition handoff:** Add the `keyframe === 0 && !truncated` early return in `#boundQueue()`, tighten the byte/delta-frame ceiling, replace `shift()` with an O(1) dequeue, change `lt` to `le` in `#behind()`, clean up `text/renderer.ts:497`, and add open-GOP B-frame + equal-timestamp rendition-switch regression tests.
4. **`js/signals`:** Delete `fn` from `#seenSubscribers`/`#seenChanged` on dispose, make `Derived` honor `readers`, delete dead line 236, and add batch dispose+resubscribe and `effect.get(derived)` tests in `js/signals/src/index.test.ts`.
5. **Verification:** Run `just js fast signals`, `just js fast browser`, `just js fast watch`, `just js fast publish`, and `just ci`.

Public API: none. Wire: none.

## Related

- [moq-dev/moq#15124](https://github.com/moq-dev/moq/pull/15124) - WebCodecs transient recovery reset and `<moq-watch>` canvas swaps
- [moq-dev/moq#15125](https://github.com/moq-dev/moq/pull/15125) - `js/publish` camera switch/reopen timestamp normalization
- [moq-dev/moq#15108](https://github.com/moq-dev/moq/pull/15108) - `js/watch` video queue cap, caption cap, and `Signal` flush
- [moq-dev/moq#15100](https://github.com/moq-dev/moq/pull/15100) - Rust rendition-switch duplicate timestamp fix
- [moq-dev/moq#15071](https://github.com/moq-dev/moq/pull/15071) - `js/signals` effect self-read suppression
