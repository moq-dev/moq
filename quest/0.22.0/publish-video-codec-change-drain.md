# [S] Drain old video track whole on codec identity change

## Goal

A video codec change ends the old track's last group whole.

Boundaries and non-goals: keep `phase = "additive"` (`just api-diff --deny` passes) and zero public API or wire changes; cover both explicit video codec changes and resizes that change the reported codec level string in `@moq/publish`.

## Plan

### Root cause

- When a video rendition's codec identity changes (`IDENTITY.video` in `js/publish/src/publication.ts:287-293`, including a resize that changes the reported codec level string published at `js/publish/src/video/encoder.ts:818`), `js/publish/src/broadcast.ts:635-643` retires the old track by calling `entry.track.finish()` and `entry.track.close()` directly when `entry.track !== entry.slot.outgoing`.
- Meanwhile, `js/publish/src/video/encoder.ts:572-592` reconfigures the existing `VideoEncoder` in place instead of restarting it through the existing `slot.drain` / `closing` teardown path (`js/publish/src/video/encoder.ts:475-481,764-782`), so the old track's open group is never flushed and cut and closing the old track resets its last group.

### Settled approach

- ✅ Restart the video encoder when codec identity changes, reusing the existing drain path (`slot.drain` / `closing` -> `encoder.flush()` + `producer.cut()` in `js/publish/src/video/encoder.ts:475-481,764-782` and bounded track retirement in `js/publish/src/publication.ts:273-276` / `js/publish/src/broadcast.ts:635-643`) instead of reconfiguring in place (rejected: flushing and cutting in place before reconfiguring; accepting the reset on codec change).
- Ensure `js/publish/src/broadcast.ts:635-643` drains the renamed track via `slot.drain` before calling `finish()` / `close()` so the old encoder finishes its last group whole on the old track while the restarted encoder begins on the new track.

### Verification

- Add deterministic unit tests in `js/publish` (e.g., `js/publish/src/video/encoder.test.ts` / `js/publish/src/broadcast.test.ts`) covering both an explicit video codec change and a resize that changes the reported codec level string, asserting that the old track's last group ends whole (not reset) and the new track starts cleanly under the new identity.
- Run `just check`.

Public API: none (behavior-only bug fix). Wire: none.

## Closes

- [#13613](https://github.com/moq-dev/moq/issues/13613)

## Related

- [#13614](https://github.com/moq-dev/moq/pull/13614) - prior work on track draining and identity changes
- [#13625](https://github.com/moq-dev/moq/pull/13625) - prior work on track draining and identity changes
