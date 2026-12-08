# [S] Preserve audio frames captured while @moq/publish encoder config resolves

## Goal

`@moq/publish` preserves audio frames captured while the encoder config probe is resolving (within existing backlog and retention bounds) instead of silently dropping them.

## Plan

Decided 2026-12-07 (maintainer, `/quest-import` of [moq-dev/moq#11032](https://github.com/moq-dev/moq/issues/11032)):
- ✅ Plan in `0.22.x-later` (rejected: closing as live-mic-only ~200 ms startup loss).

Implementation guidance:
- Currently `js/publish/src/audio/encoder.ts:372-413` (`#runCapture`) immediately reads and closes (`frame.close()`) every audio frame while `this.#pipeline` is `undefined` waiting for `#runConfig`'s async Opus probe (and AAC priming probe once [moq-dev/moq#10991](https://github.com/moq-dev/moq/pull/10991) lands), losing the first ~200 ms of paced `SampleSource` audio and `retain` history.
- Buffer pre-config frames in the existing bounded `Backlog` before `#pipeline` attaches (rather than stalling `reader.read()`, which could backpressure a shared `Capture` with other consumers), respecting existing backlog/retention caps and closing dropped overflow frames cleanly so no `AudioData` handles leak.
- Add unit tests covering pre-config frames arriving while `#runConfig` is pending for both Opus and AAC, verifying zero frame loss within backlog bounds and bounded cleanup when closed before config resolves.

Public API: none. Wire: none.

## Waiting

- moq-dev/moq: [moq-dev/moq#10991](https://github.com/moq-dev/moq/pull/10991) updates `js/publish/src/audio/encoder.ts` for AAC priming probe. Check it merged into `main`, then delete this item.

## Closes

- [#11032](https://github.com/moq-dev/moq/issues/11032)
