# [S] Guard post-effect.race continuations against same-turn teardown in watch and publish

## Goal

Async `Effect.spawn` tasks in `@moq/watch` and `@moq/publish` that resume from `await effect.race(...)` check `effect.abort.aborted` before mutating signals, creating WebCodecs/Web Audio resources, or spawning child `effect.run(...)` scopes, preventing zombie child effects, clobbered output signals, and `InvalidStateError` throws when teardown interleaves in the same microtask turn as the raced promise resolving.

Non-goals:
- Keep `phase = "additive"` (`just api-diff --deny` passes) with no public API or wire changes.
- Preserve `Effect.run()`'s tested stale-window contract (`js/signals/src/index.test.ts:1175-1215`); document `Effect.race()`'s microtask-interleaving behavior in JSDoc rather than changing `@moq/signals` semantics.

## Plan

### Root cause and microtask interleaving

`Effect.race(values)` (`js/signals/src/index.ts:1166-1168`) calls `raceUntil(values, this.#abort.signal)` (`js/signals/src/index.ts:559-591`). Even though `raceUntil` listens to `this.#abort.signal`, JavaScript's `await` introduces a microtask hop between `raceUntil` resolving with a truthy value and the `async` caller's continuation resuming:

1. A raced promise `P` resolves with `value`, queueing `M_raceUntil_then`.
2. A tracked signal changes in the same turn, queueing `M_effect_run` behind `M_raceUntil_then`.
3. `M_raceUntil_then` runs first: `raceUntil` resolves with `value` (not `undefined`), queueing `M_spawn_resume` behind `M_effect_run`.
4. `M_effect_run` (`js/signals/src/index.ts:808-856`) runs next: sets `this.#stale = true`, calls `this.#abort.abort()`, drains all `this.#dispose` cleanups (closing `AudioContext`, `VideoEncoder`, etc.), and parks awaiting `Promise.all(this.#async)`.
5. `M_spawn_resume` now resumes with **`value` defined/truthy AND `effect.abort.aborted === true` AND `effect.#stale === true`**, after every cleanup already ran.

### Verified affected call sites

1. **`Audio.Decoder.#runWorklet` leaks 6 zombie child effects and clobbers output signals (`js/watch/src/audio/decoder.ts:539-619`)**:
   - Line 545 checks only `if (!loaded) return;`, relying on the comment at lines 536-538 that `loaded` alone guards against teardown.
   - **Trigger**: `context.audioWorklet.addModule(url)` resolves right before `broadcast.in.enabled` flips `false` or `#channels` changes in the same turn. `M_effect_run` calls `context.close()` and parks on `#async`; `M_spawn_resume` sees `loaded === true` and `effect.abort.aborted === true`.
   - On Firefox and Safari (where `AudioContext.close()` does not synchronously flip `.state` to `"closed"`, as lines 537-538 note), lines 551-619 construct a dead `AudioWorkletNode` and `AudioBuffer`, immediately close them via `effect.cleanup`, pulse `this.#ring`, run `effect.cleanup` restoring `this.#out.timestamp = undefined` and `this.#out.stalled = true`, and then call `effect.run(...)` **six times** (`decoder.ts:574, 580, 586, 596, 606, 613`).
   - Because `Effect.run()` pushes child disposers into `this.#dispose` after `#drain` already ran (`js/signals/src/index.ts:1060-1068`), all 6 zombie child effects survive into Run 2 (even when Run 2 returns early because `enabled === false`), execute after Run 1's cleanups, and overwrite `this.#out.timestamp` and `this.#out.stalled` from the dead closed `ring`.

2. **`Broadcast.#readCatalog` resurrects a withdrawn/disabled broadcast back to `"live"` (`js/watch/src/broadcast.ts:918-945`)**:
   - Line 918 awaits `const next = (await scope.race([reads.next()]))?.value;` and line 922 checks only `if (!next)` without checking `scope.abort.aborted`, before writing `this.#raw.set(...)`, `this.#place(...)`, and `this.#progress.set("live")` (`broadcast.ts:934-936`).
   - **Trigger**: A catalog snapshot resolves in the same turn that the broadcast is withdrawn or disabled. `#runCatalog` reruns first: it closes `scope` (aborting `scope.abort`), clears `#raw`, sets `#progress` to `"absent"`, and returns early because there is no active/enabled broadcast. `#readCatalog` then resumes with a truthy `next` and writes the stale catalog, origin, and `"live"` status back. Its next loop iteration sees the abort (`next === undefined`), sets `finished = received` (`true`) and breaks, so the `finally` block (`if (!finished && !scope.abort.aborted)`) skips cleanup, leaving `out.catalog` populated and `out.status === "live"` until the broadcast returns.

3. **Video encoder probe calls `configure`/`encode` on a cleanup-closed `VideoEncoder` (`js/publish/src/video/quantizer.ts:217-223`, `js/publish/src/video/probe.ts:179-181`, `js/publish/src/video/encoder.ts:1154-1158`)**:
   - `probeScale` (`quantizer.ts:217-223`) checks only `if (flushed === undefined) return;`. On the same microtask interleaving, `effect.cleanup(close)` (`quantizer.ts:204`) closes `encoder` and the next loop iteration calls `encoder.encode(frame, options)` (`quantizer.ts:215`) on a closed `VideoEncoder`, throwing `InvalidStateError`.
   - `probeQuantizer` (`probe.ts:179-181`) checks only `if (!support) return;` before calling `probeScale(...)`, where `effect.cleanup(close)` runs immediately (`#stale === true`) and `encoder.configure(...)` (`quantizer.ts:212`) throws `InvalidStateError`.
   - `Video.Encoder.#detectCodec` (`encoder.ts:1154-1158`) checks only `if (!support) return;` before calling `probeEncoder(config, effect)`, hitting the same closed-encoder `configure` throw.

4. **`Device.#enumerate` overwrites device outputs after teardown (`js/publish/src/source/device.ts:148-150`)**:
   - Checks only `if (!devices) return;` after `await effect.race([navigator.mediaDevices.enumerateDevices().catch(() => undefined)])`, so under same-turn teardown it mutates `this.#out.available`, `this.#out.default`, and `this.#out.permission` after the run ended.

### Fix

1. Capture `const abort = effect.abort;` before awaiting and check `if (!loaded || abort.aborted) return;` in `js/watch/src/audio/decoder.ts:539-545`.
2. In `js/watch/src/broadcast.ts:918-936` (`#readCatalog`), capture `const abort = scope.abort;` and bail immediately (`if (abort.aborted) return;`) right after `await scope.race([reads.next()])` before mutating `#raw`, `#place`, or `#progress`.
3. Add `if (effect.abort.aborted) return;` right after `await effect.race(...)` in:
   - `js/publish/src/video/quantizer.ts:221` (`if (flushed === undefined || effect.abort.aborted) return;`)
   - `js/publish/src/video/probe.ts:180` (`if (!support || effect.abort.aborted) return;`)
   - `js/publish/src/video/encoder.ts:1155` (`if (!support || effect.abort.aborted) return;`)
   - `js/publish/src/source/device.ts:149` (`if (!devices || effect.abort.aborted) return;`)
4. Update `Effect.race` JSDoc (`js/signals/src/index.ts:1162-1168`) to document that a raced promise settling one microtask before rerun teardown still delivers its value to the `await` continuation, so callers performing side effects or calling `effect.run(...)` after `await effect.race(...)` must also check `effect.abort.aborted`.

### Verification

- Add deterministic microtask-interleaving regression tests (resolving the stubbed promise and toggling the triggering signal in the same turn so `Effect.#run()` interleaves between `raceUntil` settling and the `spawn` resuming) for:
  - `Audio.Decoder` (`js/watch/src/audio/decoder.test.ts`), using a Firefox/Safari-like `AudioContext` stub whose `close()` leaves `state !== "closed"`, asserting zero `AudioWorkletNode` construction, zero zombie child effects, and `out.timestamp === undefined` / `out.stalled === true` after disable.
  - `Broadcast` (`js/watch/src/broadcast.test.ts`), resolving a catalog snapshot in the same turn the broadcast is disabled/withdrawn and asserting `out.catalog === undefined` and `out.status !== "live"`.
  - `probeScale` / `probeQuantizer` (`js/publish/src/video/quantizer.test.ts` or `probe.test.ts`), asserting no `InvalidStateError` when rerun teardown lands right after `flush()` or `isConfigSupported()` resolves.
  - `Device` (`js/publish/src/source/device.test.ts`), asserting stale `enumerateDevices()` results do not mutate outputs after close/rerun.
- Run `just check`.

Public API: none. Wire: none.
