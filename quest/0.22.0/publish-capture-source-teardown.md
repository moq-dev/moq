# [S] Fix publish capture and file source teardown leaks and video fallback EOF hangs

## Goal

Cancelling or ending a capture source in `@moq/publish` closes any late in-flight `VideoFrame` from the capture worker and any stale `ImageBitmap` from `File.#decodeImage`, and ends `videoProcessor` (`<video>` fallback on Firefox) cleanly with EOF when the underlying `MediaStreamTrack` ends externally.

Non-goals:
- Keep `phase = "additive"` (`just api-diff --deny` passes) with no public API or wire changes.
- Do not redesign `MediaStreamTrackProcessor` browser detection, `deferred()` cancellation, or `File` demuxing (`mediabunny`).

## Plan

### Verified bugs, call chains, and trigger scenarios

1. **Worker `TrackProcessor` leaks a late in-flight `VideoFrame` arriving after `close()` (`js/publish/src/video/processor.ts:181-185, 227-267`)**:
   - The capture worker transfers one frame per `pull` (`js/publish/src/video/capture-worker.ts:4-7`), and `workerProcessor`'s `pull()` awaits `worker.next()` in the same turn it posts `{ type: "pull" }`.
   - **Trigger**: The stream is cancelled mid-pull (`workerProcessor` `cancel()` -> `worker.close()` at `processor.ts:183, 260-266`). `close()` calls `push({ type: "error", message: "worker terminated" })`, settling `waiting`, and calls `worker.terminate()`. If a `{ type: "frame", frame: VideoFrame }` message already posted by the worker is delivered after `waiting` was cleared, `worker.onmessage` pushes it onto `queue` with no reader left, leaking the `VideoFrame` unclosed (and setting `worker.onmessage = null` would instead discard the late frame unclosed).

2. **`videoProcessor` (`<video>` fallback on Firefox) never emits EOF when `track` ends externally (`js/publish/src/video/processor.ts:276-318`)**:
   - `videoProcessor` never listens for `track`'s `"ended"` event and never checks `track.readyState === "ended"` in `start()` or `pull()`.
   - **Trigger**: On Firefox (which falls back to `<video>`), a camera disconnects or the user clicks the browser's "Stop sharing" button while `Frames` (`js/publish/src/video/capture.ts`) is reading from `videoProcessor`:
     - If `track` ends before `loadedmetadata` fires (`processor.ts:292-297`), `onloadedmetadata` never fires and `start()` stays pending, so the reader waiting on `pull()` never observes EOF.
     - If `track` ends while `pull()` is awaiting `video.requestVideoFrameCallback(...)` (`processor.ts:299-312`), the callback never fires again and `pull()` stays pending forever instead of calling `controller.close()`, so `Frames` never sees EOF.

3. **`File.#decodeImage` leaks `ImageBitmap` on file change or disable (`js/publish/src/source/file.ts:103-106, 122-127`)**:
   - In `File`'s constructor effect (`file.ts:103-106`), `this.#decodeImage(file, effect, onError)` (and `this.#decodeMedia`) is invoked directly rather than via `effect.spawn(...)`, so `effect.#async` stays empty.
   - In `#decodeImage` (`file.ts:122-127`):
     ```ts
     const bitmap = await createImageBitmap(file);
     effect.cleanup(() => bitmap.close());
     if (signal.aborted) return;
     ```
   - **Trigger**: `this.file` changes to another file or `undefined`, or `this.in.enabled` flips `false`, while `createImageBitmap(fileA)` is pending. Because `effect.#async` is empty, `Effect.#run()` immediately opens Run 2 and resets `effect.#stale = false` (`js/signals/src/index.ts:865-869`). When `createImageBitmap(fileA)` resolves, `effect.cleanup(() => bitmap.close())` runs BEFORE `if (signal.aborted) return;`, sees `effect.#stale === false`, and pushes `bitmapA.close()` onto **Run 2's** `#dispose` list instead of closing it immediately. The uncompressed `ImageBitmap` leaks for the entire lifetime of `fileB` or indefinitely while `File` is disabled/cleared.

### Fix

1. In `js/publish/src/video/processor.ts` (`handle`, lines 227-267):
   - Track `let closed = false;`. In `close()` (idempotent), set `closed = true`, drain any existing `queue` entries calling `if (msg.type === "frame") msg.frame.close()`, settle `waiting` with `{ type: "error", message: "worker terminated" }`, keep `worker.onmessage` closing any late `{ type: "frame", frame }` that arrives after `close()` (rather than setting `worker.onmessage = null` or pushing to `queue`), clear `onerror`/`onmessageerror`, and call `worker.terminate()`.
2. In `js/publish/src/video/processor.ts` (`videoProcessor`, lines 276-318):
   - In `start()`, bail cleanly if `track.readyState === "ended"` or if `track` fires `"ended"` before `loadedmetadata` (or `video` fires `"error"`), cleaning up listeners and `video.srcObject = null`, so the subsequent `pull()` immediately calls `controller.close()`.
   - In `pull(controller)`, check `if (track.readyState === "ended") { cleanup(); controller.close(); return; }`, and listen for `track`'s `"ended"` event while awaiting `requestVideoFrameCallback` so external track end cancels the callback, clears `video.srcObject = null`, calls `controller.close()`, and resolves `pull()`. Remove the `"ended"` listener in `cancel()` and on EOF.
3. In `js/publish/src/source/file.ts` (`file.ts:103-106, 122-127`):
   - Check `if (signal.aborted) { bitmap.close(); return; }` **before** calling `effect.cleanup(() => bitmap.close())` (and wrap `decode` in `effect.spawn` or keep explicit post-await abort guards before every `effect.cleanup` registration so unspawned tasks can never register cleanups onto a later run).

### Verification

- Add unit tests in `js/publish/src/video/processor.test.ts` covering:
  - `workerProcessor` / `handle.close()` closing a late in-flight `VideoFrame` delivered via `onmessage` after `cancel()`/`close()` settled the pending `pull()`.
  - `videoProcessor` closing with EOF (`{ done: true }`) when `track` ends before `loadedmetadata` and when `track` fires `"ended"` while `pull()` is awaiting `requestVideoFrameCallback`, without leaking the `"ended"` listener on `cancel()`.
- Add a unit test in `js/publish/src/source/file.test.ts` where `createImageBitmap` resolves after `file.file.set(undefined)` / `file.in.enabled.set(false)` and assert `bitmap.close()` is called immediately (without needing `file.close()`).
- Run `just check`.

Public API: none. Wire: none.
