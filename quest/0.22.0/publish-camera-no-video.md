# [S] @moq/publish: fail Camera cleanly and release mic when no video device exists

## Goal

When a user selects **Camera** in `<moq-publish>` / `<moq-publish-ui>` on a machine with no video input (or when video capture fails with no device), fail the Camera source loudly: stop and release the microphone immediately (closing the browser recording indicator), explain why ("No camera found"), and keep the source picker visible so the user can choose Screen or File without reloading.

Non-goals: publishing audio-only when Camera is selected with no webcam, or changing audio-only / microphone-only publishing flows when video is explicitly disabled.

## Plan

Decided 2026-12-05 (maintainer, `/quest-import` of [moq-dev/moq#10747](https://github.com/moq-dev/moq/issues/10747)): ✅ fail the Camera source loudly, release the mic immediately, show why ("No camera found"), and keep the source picker visible (rejected: publishing audio-only and announcing the broadcast with a notice).

Guidance:

- Root cause verified in `js/publish/src/announce.ts:40-43` and `js/publish/src/ui/components/center.ts:43-50`:
  - `announce.ts` waits for `(!videoEnabled || video) && (!audioEnabled || audio)` when `source === "camera"`, so when camera capture fails (`no video devices found`) the broadcast never announces while the microphone keeps capturing and encoding opus.
  - `center.ts` hides the source picker whenever `source !== undefined`, trapping the user on a grey `CAMERA FAILED` badge with no way to switch to Screen or File.
- When `source === "camera"` with video enabled and camera capture fails with a terminal no-device/unavailable error:
  - Tear down/release the companion microphone capture so the browser's mic indicator stops immediately and nothing encodes into the void.
  - Surface a clear user-facing error notice (e.g. "No camera found") while keeping (or returning to) the source picker so the user can pick another source without reloading.
  - Preserve recovery/retry behavior for transient mid-stream camera disconnect if already live, or make sure the boundary between initial missing device vs already-announced device swap is explicit and tested.
- Add unit tests in `js/publish/src/` verifying that selecting Camera when video capture fails releases the microphone track, never announces, surfaces the error, and leaves the source picker usable.

Public API: none (UX and capture lifecycle bug fix). Wire: none.

## Closes

- [#10747](https://github.com/moq-dev/moq/issues/10747)

## Related

- [@moq/publish: fit source picker in narrow players and hide Screen without getDisplayMedia](/quest/0.22.0/publish-picker-layout.md) - touches the same source picker component
