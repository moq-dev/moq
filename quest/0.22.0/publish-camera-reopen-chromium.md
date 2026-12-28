# [S] Fix reopened camera VideoFrame leak on Chromium before 160 in @moq/publish

## Goal

Eliminate the reopened-camera stall in `@moq/publish` on Chromium versions before 160 (`crbug 586747255`), where stopping a camera `MediaStreamTrack` while `MediaStreamTrackProcessor` has an outstanding `reader.read()` leaks a `VideoFrame` until GC and silences the camera after ~3 reopens.

Specifically:
- Have `TrackProcessor`'s main-thread `MediaStreamTrackProcessor` path read from its own `track.clone()` and, on cancel, race settling/closing the single outstanding `reader.read()` against a short bounded timeout before calling `reader.cancel()` and stopping the clone.
- Align `capture-worker.ts` / `workerProcessor` teardown ordering so the worker settles or bounds any outstanding read before cancelling its reader and stopping its transferred clone.
- Add unit tests and a browser regression test covering repeated camera reopen, frame arrival during teardown, and a wedged no-frame timeout.

Non-goals: public API or wire changes, keeping the underlying camera open indefinitely on a wedged/stalled device, or dropping support for Chromium < 160.

## Plan

Imported 2026-12-27 from [#14628](https://github.com/moq-dev/moq/issues/14628).

Decided 2026-12-27 (maintainer, `/quest-import` of [#14628](https://github.com/moq-dev/moq/issues/14628)): ✅ plan `[S]` in `0.22.0` to read from `track.clone()` on the main-thread `MediaStreamTrackProcessor` path, settle/close the single outstanding `reader.read()` within a short bounded timeout before cancelling the reader and stopping the clone, align `capture-worker.ts` teardown ordering, and cover with unit + browser regression tests (rejected: closing as fixed upstream in Chromium 160).

Verified locations on `origin/main`:

- `js/publish/src/source/camera.ts:135-145`: `Source.Camera` effect cleanup stops `stream.getTracks()` immediately on camera close/reopen.
- `js/publish/src/video/processor.ts`:
  - `TrackProcessor` (`lines 15-20`): passes caller's `track` directly to `new MediaStreamTrackProcessor({ track })` on the main-thread Chromium path.
  - `rewrite` (`lines 105-122`): calls `reader.cancel(reason)` directly in `cancel()` without tracking or settling the in-flight `reader.read()`.
  - `workerProcessor` (`lines 125-185`): transfers `source.clone()` to the worker and calls `worker.close()` immediately in `cancel()` without orderly teardown.
- `js/publish/src/video/capture.ts:147,199,255-265`: constructs `TrackProcessor(normalizeSource(source).track)`, parks the demand stream on `await active.changed()` when `active.peek() === 0` (no readers attached), and cancels `reader` on teardown while a `pending` read may be open.
- `js/publish/src/video/types.ts:5`: `Video.Capture` accepts a raw caller-owned `StreamTrack` directly (in addition to `Source.Camera`), so callers may call `track.stop()` or toggle `track.enabled` on their own track without clearing `source`.
- `js/publish/src/video/capture-worker.ts:84-91`: `stop()` calls `void reader?.cancel()` without awaiting it and immediately calls `source?.stop()`.

### Design and implementation

1. **Main-thread `TrackProcessor` clone + bounded read-settle teardown (`js/publish/src/video/processor.ts`)**:
   - In `TrackProcessor`, when `"MediaStreamTrackProcessor" in self`, clone the caller's track (`const clone = track.clone()`) and build `new MediaStreamTrackProcessor({ track: clone })` so `Source.Camera` (or an app) stopping the original `track` does not abort the processor mid-read.
   - Respect caller-owned `StreamTrack` lifecycle (`js/publish/src/video/types.ts:5`) so stopping or muting a raw track passed to `Video.Capture` never keeps the camera publishing behind the caller's back:
     - If `track.readyState === "ended"` before starting, return an immediately closed stream without leaving a live clone.
     - In `pull(controller)`: mirror `clone.enabled = track.enabled` before reading; if `track.readyState === "ended"` before or after the single in-flight `pending = reader.read()` settles, immediately close any returned `VideoFrame`, await `reader.cancel()`, stop `clone`, and call `controller.close()`. (Note that browsers do not fire `"ended"` on `track.stop()`, so checking `track.readyState === "ended"` on every pull and frame arrival catches caller `track.stop()` while active after at most the one in-flight read settles, avoiding both the Chromium < 160 `VideoFrame` leak and a zombie live camera; also attach an `"ended"` listener on `track` for device-initiated end.) Document in `TrackProcessor` that `applyConstraints` on a caller-held track does not automatically propagate to the internal clone on Chromium.
     - Do not hold a live `track.clone()` while `Video.Capture` is parked (`js/publish/src/video/capture.ts:199`, `active.peek() === 0` after the initial frame): when the last reader detaches, tear down the active `TrackProcessor` (running the bounded read-settle + `reader.cancel()` + `clone.stop()` path so no frame leaks) and rebuild `TrackProcessor` on the next reader demand (`active > 0`) if `track.readyState !== "ended"`. This guarantees that an app calling `track.stop()` on a raw `StreamTrack` while no readers are attached never leaves a live clone or camera indicator running.
   - In `rewrite(source, cleanup)` (tracking the single in-flight `pending = reader.read()` promise):
     - In `pull(controller)`: store `pending = reader.read()`, clear it once settled, and if `cancelled` or `track.readyState === "ended"` became true while awaiting, immediately call `value?.close()`, clean up (`reader.cancel()` + `clone.stop()`), and end without enqueuing.
     - In `cancel(reason)`: set `cancelled = true`. If `pending` is in flight, race `pending.then(({ value }) => value?.close(), () => {})` against a short bounded timer (e.g. ~100-200 ms using `@moq/clock`'s `sleep` / `AbortController`, grounded in Chromium delivering the in-flight camera frame within one frame interval ~16-50 ms while bounding teardown on a wedged camera).
     - After the race settles (either the in-flight read delivered & closed its `VideoFrame` or the bounded timeout fired), `await reader.cancel(reason)` (ignoring cancel errors) and finally `clone.stop()` in `finally` on every close/error/cancel path so the camera hardware is never leaked. Ensure any late resolution of `pending` after timeout still closes its `VideoFrame` (`pending.then(({ value }) => value?.close(), () => {})`) so no frame ever leaks.
2. **Align `capture-worker.ts` and `workerProcessor` teardown ordering**:
   - Add a `stop` message in `ToWorker` (or await reader cancellation before `source?.stop()`) so `capture-worker.ts` tracks its single in-flight `reader.read()`, settles/closes any frame arriving during teardown within the same bounded timeout (never posting a transferred frame after stop), awaits `reader.cancel()`, and only then calls `source?.stop()`.
   - Update `workerProcessor`'s `cancel()` in `js/publish/src/video/processor.ts` to signal stop and bound waiting before `worker.close()`, closing any `frame` message that arrives during teardown.
3. **Tests and verification**:
   - **Unit tests (`js/publish/src/video/processor.test.ts` or sibling test)**: mock `MediaStreamTrack` (with `clone()`/`stop()`/`enabled`/`readyState`) and `MediaStreamTrackProcessor` / `ReadableStream` to assert:
     - Stopping the caller's original track while `pull()` is awaiting `reader.read()` settles and `.close()`s the single in-flight frame, cancels the clone's reader, stops `clone`, and ends the stream (preventing both the Chromium < 160 leak and zombie publishing when a caller stops its own track without clearing `Video.Capture`).
     - Parking `Video.Capture` (last reader detaches) tears down the `TrackProcessor` and stops its `clone` so stopping a raw caller `StreamTrack` while parked leaves no live clone or camera running, and a later reader reattaching while the raw track is still live rebuilds `TrackProcessor` cleanly.
     - Calling `cancel()` while `pull()` is awaiting `reader.read()` awaits and `.close()`s the pending frame before `reader.cancel()` and `clone.stop()` run (verified by call-order log).
     - Toggling `track.enabled = false` mirrors onto the clone before subsequent reads.
     - A wedged stream that never resolves `reader.read()` hits the bounded timeout, runs `reader.cancel()` and `clone.stop()` without hanging, and still closes any late-resolving `VideoFrame`.
     - Normal EOF / error paths stop the clone and release resources cleanly.
     - Worker teardown ordering matches the main-thread contract.
   - **Browser regression test**: add a Chromium browser test (with `--use-fake-device-for-media-stream --use-fake-ui-for-media-stream`, reproducing the busy-main-thread mid-read close/reopen cycle from [#14628](https://github.com/moq-dev/moq/issues/14628) through `Source.Camera` / `Video.Capture` for >= 10 cycles) asserting every reopen delivers its first frame within budget with no leaked `VideoFrame`s or `live + 0 frames` stall.
   - Run `just js fast publish`, the Chromium browser test, and `just check`.

Public API: none. Wire: none.

## Closes

- [#14628](https://github.com/moq-dev/moq/issues/14628)
