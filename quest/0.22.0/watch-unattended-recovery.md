# [S] Reset transient WebCodecs decoder recovery on healthy playback and bound moq-watch canvas swaps

## Goal

Reset `@moq/watch`'s transient WebCodecs decoder restart budget after healthy media resumes (and add bounded transient codec restart for audio), and bound `<moq-watch>`'s existing `InvalidStateError` canvas replacement loop so long-running unattended embeds recover across repeated transient glitches without hidden retry timers or unbounded DOM thrash.

Non-goals: adding an `isTerminal` error classifier on `@moq/net` `Connection` (violates `AGENTS.md`'s opaque-error rule; auth terminality is application token policy), moving DOM `<canvas>` replacement or hidden internal retry timer/backoff loops into DOM-free `Watch.Player` (already settled as caller-driven `Player.retry()` in [watch-player-retry-and-room-member-options.md](/quest/0.23.x/watch-player-retry-and-room-member-options.md)), duplicating online/visibility/first-dial reconnect behavior already in `js/net/src/connection/reload.ts` or WebGPU device-loss recovery already in `js/browser/src/video/renderer.ts`, or adding any new public API.

## Plan

Decided 2026-12-30 (maintainer, `/quest-import` triage of `#15021`): ✅ plan trimmed `[S]` covering only the three verified internal recovery gaps below plus promoting [reconnect-retry-from-startup.md](/quest/0.23.x/reconnect-retry-from-startup.md) from `0.24` to `0.23.x`; drop `@moq/net` `isTerminal`, `Watch.Player`-level DOM canvas replacement, and `Watch.Player` internal retry timers (rejected: keeping startup retry in `0.24`; adding the full requested public recovery API and error classifier, which conflicts with `AGENTS.md`'s opaque-error rule and `#14880`'s caller-driven `Player.retry()`).

Decided 2026-12-31 (maintainer, `/quest-plan` `0.23` audit): ✅ promote from `0.23.x` to `0.22.0` ahead of `0.23.0` so the permanent video `#restarted` latch, missing audio codec restart, and unbounded `<moq-watch>` `<canvas>` DOM replacement loop are fixed before cutting `0.23.0` (rejected: leaving in `0.23.x` behind the `0.23.0` cut).

### Already shipped on `main` (do not duplicate)

- `js/net/src/connection/reload.ts:91-118,560-615,936,1013,1021,1030,1139,1453-1484`: browser `window` `online`/`offline`, `navigator.connection` `change`, `pagehide`/`pageshow`/`freeze`/`resume`/`visibilitychange` wakeups, `#13063` single-attempt first-dial retry (`recovery: "page"`), and terminal `recovery: "never"` stops (caller JWT conflict, ended auth handle, refused GOAWAY redirect).
- `js/net/src/error.ts:500-548`: request-level `Errors.Retry` and `Errors.retry(err)`.
- `js/browser/src/video/renderer.ts:154-194`: automatic WebGPU `GPUDevice`-loss replacement loop (`#useGpu`), surfacing `DOMException(..., "InvalidStateError")` only when `probe()` finds no replacement device.

### Implementation guidance

Zero new public API, zero hidden retry timers, and zero error-variant branching for protocol/recovery control flow beyond `<moq-watch>`'s existing `RendererOutput.error` `InvalidStateError` contract (`js/watch/src/video/renderer.ts:45-51`).

1. **Reset video decoder transient restart budget on sustained healthy playback (`js/watch/src/video/decoder.ts:748-750,921,1168-1226,1532,1565-1581`)**:
   - Today, `Rendition.#restarted` (`decoder.ts:921`) is latched by `#fail()` (`decoder.ts:1565-1581`, added in `#13060`) and never cleared for the rendition's lifetime, so a second transient WebCodecs glitch hours later fatally sets `this.fault` and latches `video.out.error`.
   - Track `#recoveredAt?: Instant` alongside `#restarted?: Error` on `Rendition`:
     - Clear `#recoveredAt = undefined` in `#fail()` and `#onBreak()`.
     - Pass the producing `decoder` into `present()` (`decoder.ts:1138-1180`, verifying `this.#codec === decoder` before updating recovery state so late outputs from a retired codec are ignored). Once a frame presents (`this.timestamp.set(timestamp)`) while `this.#restarted !== undefined`, stamp `#recoveredAt ??= now()`, and once `now().since(this.#recoveredAt).ge(HEALTHY)` (a documented constant such as `Duration.secs(5)` checked inline via `@moq/clock` `now()`, with zero background timers), clear `#restarted = undefined` and `#recoveredAt = undefined`.
     - Requiring sustained healthy presentation rather than clearing on the first decoded keyframe ensures that a persistently broken stream (such as a corrupt delta crashing every GOP right after a valid keyframe) and existing back-to-back failure tests (`failTwice` in `js/watch/src/video/decoder.test.ts:1087-1098`) still exhaust the restart budget, fall back to a backup rendition if available, and latch `video.out.error` otherwise.
   - Preserve `#onFinish()` (`decoder.ts:1532`) so losing the tail with no recovery still reports `#restarted` when appropriate.

2. **Add bounded transient codec restart for `Audio.Decoder` (`js/watch/src/audio/decoder.ts:230-235,870-885,1015-1035,1218-1255,1394-1409`)**:
   - Today, any `AudioDecoder` error (`decoder.ts:1026`) immediately sets `failure`, which runs `fail()` (`decoder.ts:870-885`) and latches `#undecodable` (`decoder.ts:230`) with zero automatic restart.
   - Keep initial startup `decoder.configure(decoderConfig)` failures (`decoder.ts:1040`), `AudioWorklet`/graph load failures (`#unrenderable`, `decoder.ts:232`), `maxAge` `RangeError` (`decoder.ts:915`), and container read errors (`spawnFatal`) immediately fatal, matching `Video.Decoder`.
   - Once configured and decoding inside `#decodeTrack()`, mirror `Rendition`'s single-slot transient codec restart + sustained healthy reset:
     - Construct `AudioDecoder` through a local `open()` helper guarded by active-codec identity (`current === decoder && !effect.abort.aborted`) and close `current` in `effect.cleanup`.
     - Route runtime `AudioDecoder` failures (async `error` callback, `decode()` / `reset()` / `configure()` / `flush()` throws) through a local `failCodec(decoder, err)` handler:
       - Ignore stale callbacks from a retired codec (`current !== decoder`) or aborted `effect`.
       - Close the failed codec, clear `current = undefined`, wake any parked `decodeQueueSize > 0` `"dequeue"` wait (`decoder.ts:1218-1231`) so an errored codec never hangs the decode loop, release pending ring accounting (`if (attempt.active.peek()) this.#ring.peek()?.dropped()`), and clear `attempt.expected` and `attempt.resample`.
       - If `restarted` is already set (a second codec error before sustained healthy PCM output resumed), escalate fatally via `failure.set(error)` so `fail()` latches `#undecodable` without double-counting `stats.errors`.
       - Otherwise record `restarted = error`, clear `recoveredAt = undefined`, increment `stats.errors` once (`this.#count(key, { errors: 1 }, ...)`), drop `Terminal`'s packet history (expose a helper on `Terminal` invoking `#forget()` in `js/watch/src/audio/terminal.ts:225-230`) alongside `order.reset()` and `terminal.update({ kind: "gap" }, attempt.read)` so the codec epoch resets without replaying the packet that crashed the decoder as pre-roll (`js/watch/src/audio/terminal.ts:171-183,210-223`, which would otherwise re-crash the replacement decoder on any rendition with a non-zero `warmup` because `#decode` records packets in `#history` immediately after `decoder.decode()` returns, before an async `error` callback arrives) while keeping the shared clock, `AudioContext`, worklet, and ring intact, and open+configure a replacement `AudioDecoder` when the next audio chunk arrives (WebCodecs audio chunks are all `"key"`).
     - When `#emit` lands usable PCM (`landed !== undefined`) from the active replacement codec while `restarted !== undefined`, stamp `recoveredAt ??= now()`, and once `now().since(recoveredAt).ge(HEALTHY)` (same `Duration.secs(5)` window checked inline via `@moq/clock`, zero timers), clear `restarted = undefined` and `recoveredAt = undefined`.
     - In `#onFinish()` (`decoder.ts:1394-1409`), guard `decoder.flush()` against failure and escalate `restarted` if no replacement succeeded and nothing landed.

3. **Bound `<moq-watch>`'s `InvalidStateError` canvas replacement loop (`js/watch/src/element.ts:493-500`)**:
   - Today, `#mount(scope)` unconditionally calls `canvas?.replaceWith(canvas.cloneNode())` whenever `this.renderer.out.error?.name === "InvalidStateError"`. Permanent WebGPU device loss already terminates after one swap because `probe()` returns a reason string (`js/browser/src/video/renderer.ts:109-121`, `js/browser/src/video/renderer.test.ts:511`), so `backend="auto"` falls back to Canvas2D and `backend="webgpu"` surfaces `NotSupportedError`. The unbounded DOM replacement loop occurs when `canvas.getContext("2d")` (or `canvas.getContext("webgpu")` under `backend="webgpu"`) returns `null` on every fresh cloned `<canvas>` (`js/browser/src/video/renderer.ts:124-133,143-147`).
   - Inside `#mount(scope)`, bound consecutive swaps to a small documented cap (`MAX_CANVAS_SWAPS = 3`, grounded as finite transient context-acquisition tolerance per `AGENTS.md`):
     - Track `swaps = 0` and `lastSwap?: Node`.
     - Reset `swaps = 0` on any paint after a swap (`scope.run` watching `this.renderer.out.timestamp`: when `effect.get(this.renderer.out.timestamp) !== undefined`, set `swaps = 0`). Because `#runRender` clears `out.frame` whenever there is no surface (`js/browser/src/video/renderer.ts:204-210`), `renderer.out.timestamp` is `undefined` while `getContext()` is failing and becomes defined only once a replacement canvas actually creates a surface and paints a frame.
     - Also reset `swaps = 0` and `lastSwap = undefined` in `setCanvas()` whenever the observed `<canvas>` is not `lastSwap` (so an external caller manually inserting a fresh `<canvas>` gets a fresh budget, as does remounting `<moq-watch>`).
     - When `this.renderer.out.error?.name === "InvalidStateError"`: if `swaps >= MAX_CANVAS_SWAPS`, skip `replaceWith` so `renderer.out.error` remains surfaced cleanly without DOM thrash; otherwise increment `swaps`, clone `const next = canvas.cloneNode()`, record `lastSwap = next`, and call `canvas.replaceWith(next)`.
     - Leave `NotSupportedError` untouched (zero swaps).

### Tests & verification

- `js/watch/src/video/decoder.test.ts`:
  - Recover from a transient decoder error, advance `Manual` clock past `HEALTHY` with presented frames, and verify a second transient error recovers again at the next keyframe without latching `video.out.error`.
  - Negative controls: existing `failTwice` and rendition-fallback tests stay green; a corrupt-delta-per-GOP loop (keyframe presents, delta fails before `HEALTHY`) still exhausts the budget and latches `video.out.error` / falls back; late outputs/errors from a closed codec do not corrupt the replacement's budget.
- `js/watch/src/audio/decoder.test.ts`:
  - Recover from a transient `AudioDecoder` failure (both async `error` callback and synchronous `decode` throw, including while parked on `decodeQueueSize > 0`) on the same subscription/ring without latching `audio.out.error` or resetting the shared clock; advance `Manual` clock past `HEALTHY` with emitted PCM and verify a second transient error recovers again.
  - Warmup poison test: on a rendition with a non-zero `warmup` (such as Opus), deliver one corrupt packet that fails any `AudioDecoder` instance decoding it via its async `error` callback, and verify the replacement decoder drops `Terminal`'s history rather than replaying the bad packet in pre-roll and recovers cleanly on the next good packet.
  - Negative controls: back-to-back `AudioDecoder` failures before `HEALTHY` latch `audio.out.error`; initial `configure()` failure, worklet failure (`#unrenderable`), and `maxAge` `RangeError` fail immediately without restarting; late callbacks from a retired `AudioDecoder` are ignored.
- `js/watch/src/element.test.ts`:
  - When `getContext()` returns `null` on every cloned `<canvas>`, `<moq-watch>` swaps `<canvas>` at most `MAX_CANVAS_SWAPS` times and then leaves `renderer.out.error` (`InvalidStateError`) surfaced with zero further swaps.
  - When a replacement `<canvas>` obtains a working context and paints a frame (`renderer.out.timestamp` becomes defined), the swap counter resets so a subsequent transient `InvalidStateError` recovers again.
  - Negative controls: `NotSupportedError` triggers zero swaps; manually replacing `<canvas>` with a new node resets an exhausted counter.
- Run `just js fast watch`, `just check`, and `just ci`.

Public API: none. Wire: none.

## Closes

- [#15021](https://github.com/moq-dev/moq/issues/15021)

## Related

- [Add Player.retry() and forward Room/Remote video/audio defaults to Member](/quest/0.23.x/watch-player-retry-and-room-member-options.md) - sibling caller-driven `Player.retry()` recovery settled in `#14880`
- [Expose retry_from_startup across moq-tokio, moq-ffi, and @moq/net](/quest/0.23.x/reconnect-retry-from-startup.md) - opt-in startup reconnect retries promoted from `0.24` to `0.23.x` alongside this quest
