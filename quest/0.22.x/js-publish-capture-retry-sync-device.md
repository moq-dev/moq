# [S] Add retry() on Camera/Microphone and synchronous Device.out.requested in @moq/publish

## Goal

Applications using `@moq/publish` capture sources can retry a failed `Camera` or `Microphone` with a single `retry()` call, and once the device inventory (`device.out.available`) has loaded, can set `device.preferred` immediately before enabling capture without briefly opening the previous or default device, removing async microtask choreography in callers like `hang.live`.

## Plan

Decided 2026-12-13 (maintainer, `/quest-import` of [moq-dev/moq#11494](https://github.com/moq-dev/moq/issues/11494)):
- ✅ Add `retry(): void` on `Camera` and `Microphone` and make `Device.out.requested` update synchronously when `preferred` changes (deduplicated against unrelated `available` device-list churn), so setting `device.preferred` then enabling capture is atomic with minimal new API (rejected: adding `selectDevice()` / `enable({ device })` methods that clash with read-only `in.enabled`; closing and leaving workarounds in callers).

Implementation guidance:

- **`Camera.retry()` and `Microphone.retry()` (`js/publish/src/source/camera.ts`, `js/publish/src/source/microphone.ts`)**:
  - Add a public `retry(): void` method on both `Camera` and `Microphone`. When enabled, call `this.#retry.refund()` so a spent or backing-off capture immediately restarts with a fresh retry budget without toggling `in.enabled` off and on; make it a safe no-op when disabled or closed (and avoid restarting an already healthy live capture).
- **Synchronous, deduplicated `Device.out.requested` (`js/publish/src/source/device.ts`)**:
  - Replace the asynchronous `#runRequested` effect with a synchronous derived `Getter<string | undefined>` over `[this.preferred, this.out.available]` so `device.out.requested.peek()` immediately reflects `preferred && known ? preferred : undefined` right after `device.preferred.set(deviceId)` once `out.available` is populated.
  - Keep `requested` as `undefined` while `out.available` is `undefined` (before permission or initial `enumerateDevices()` settles): pinning an unverified saved `deviceId` before enumeration would pass `{ exact: preferred }` to `getUserMedia` and fail terminally with `OverconstrainedError` if the saved device was unplugged (preserving the contract tested in `js/publish/src/source/device.test.ts`).
  - Deduplicate notifications on `out.requested` (comparing `string | undefined` with `!==`) so unrelated `devicechange` / `out.available` updates that leave the resolved `requested` device unchanged never notify subscribers or restart a healthy capture (`js/publish/src/source/camera.ts` explicitly relies on that guarantee).
- Add unit tests in `js/publish/src/source/device.test.ts` and `js/publish/src/source/retry.test.ts` verifying: (1) `retry()` immediately reopens a spent capture without toggling `enabled`, and is a no-op when live or disabled; (2) once `out.available` is loaded, setting `device.preferred` synchronously updates `device.out.requested.peek()` and enabling in the same tick calls `getUserMedia` once with the chosen deviceId; (3) while `out.available` is `undefined`, `requested` remains `undefined`; (4) unrelated `available` device churn does not re-trigger capture while `requested` is unchanged.
- Additive in `0.22.x`; update `api/*.api.md` snapshots and confirm `just api-diff --deny` passes.
- Unblocks `moq-dev/hang.live`'s `quest/m2/adopt-moq-capture-controls.md` once published/bumped.

## Closes

- [#11494](https://github.com/moq-dev/moq/issues/11494)
