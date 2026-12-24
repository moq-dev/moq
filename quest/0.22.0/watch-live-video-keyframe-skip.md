# [S] Skip trailing live video to the newest queued keyframe

## Goal

Live video that trails the playout clock by more than the max delay skips to the newest queued keyframe at or before the playout clock (or the earliest queued keyframe after it if none is at or before the playout clock).

Non-goals: moving `@moq/watch` playback into a worker ([watch-worker](/quest/0.24/watch-worker.md)); changing DVR playback (which paces historical media rather than chasing live); truncating a single GOP mid-group (dropping deltas breaks decoder reference chains, so catch-up within one long group stays bounded by group length); public API or wire changes.

## Plan

### Root cause

- [moq-dev/moq#12623](https://github.com/moq-dev/moq/pull/12623) capped decoded/in-flight pictures at `MAX_DECODED = 4` (`js/watch/src/video/decoder.ts:33`) by buffering accepted encoded frames in `Rendition.#queue` (`js/watch/src/video/decoder.ts:869-874`) and submitting them in FIFO order once `#parked + decodeQueueSize < MAX_DECODED` (`js/watch/src/video/decoder.ts:1248-1287`).
- In live mode (`!this.#refill && this.sync.playing.peek()`), `#pump` never awaits `#waitForSpace` (`js/watch/src/video/decoder.ts:1244`), so `#queue` grows without bound whenever the main thread or `VideoDecoder` falls behind incoming video on a busy page.
- Because the submit loop pops `#queue` strictly FIFO and `#late` (`js/watch/src/video/decoder.ts:1567`) only rejects frames older than the last rendered picture (`this.timestamp.peek() ?? this.#resume`) rather than comparing against `sync.now()`, the decoder keeps spending work on stale GOPs and falls further behind indefinitely. Downstream `hang.live` currently carries a workaround.

### Design

- **Live-only skip predicate**: apply only in live playback (`!this.#refill`, i.e. `this.sync.mode.peek() === "live"`) once the clock is anchored (`const now = this.sync.now()`, `now !== undefined`). A queued head frame trails past max delay when `now.saturatingSub(head.timestamp).gt(this.sync.out.maxDelay.peek())` (respecting `Sync.out.maxDelay = delay + lookahead`, including `0` for `"instant"`).
- **Skip target without jumping past `now`**: live `#queue` can hold media up to `delay + lookahead` ahead of `now`, and `Clock.wait` parks future keyframes until their turn. When the head of `#queue` trails `now` by more than `maxDelay`, scan `#queue` before any `"finish"` item for the newest queued keyframe (`item.kind === "frame" && item.frame.keyframe`) with `frame.timestamp.le(now)`; if none exists at or before `now`, fall back to the earliest queued keyframe after `now`. Drop everything before the chosen keyframe (when it is past index 0).
  - Run the skip both when a new keyframe is enqueued while `#queue` is already trailing (so `#queue` stays bounded to at most one trailing GOP plus newer media even while blocked on `MAX_DECODED`) and before submitting the next queued item in the decode loop (`js/watch/src/video/decoder.ts:1248-1287`).
  - If no later keyframe is queued (a single long GOP), keep decoding rather than dropping deltas mid-group; catch-up remains bounded by group length.
- **Codec and buffer invariants across a skip**:
  - Match shipped forward-gap handling (`js/watch/src/video/decoder.ts:1373-1375, 1475-1484`): mark `#holed = true` without forcing a `decoder.reset()` on a forward skip, so the codec continues into the newer keyframe without re-initialization hitches or dropping in-flight chunks (and `#resetAtKeyframe` still resets if timestamps ever rewind).
  - Refuse any open-GOP leading pictures queued after the chosen keyframe whose `timestamp < keyframe.timestamp`, and reconcile `#buffered` / `#previous` / `#cuts` so skipped spans are not reported as decoded.

### Verification

- Add deterministic mocked-clock unit tests in `js/watch/src/video/decoder.test.ts` (under `live decode-ahead backpressure`, using `@moq/clock` `manual()`):
  - Stall decoding at `MAX_DECODED` while multiple live GOPs arrive and advance the clock past `maxDelay`; assert `#queue` skips directly to the newest queued keyframe at or before `now` without submitting superseded intermediate GOPs, stays bounded while blocked, and resumes on-time presentation without calling `decoder.reset()`.
  - With a multi-second `delay` or `lookahead` where `#queue` holds both stale GOPs behind `now` and future GOPs ahead of `now`, assert the skip lands on the newest keyframe at or before `now` (or the earliest after `now` if none is at or before `now`) rather than jumping to the furthest future keyframe and freezing.
  - Assert no skip occurs when only a single long GOP is queued (no later keyframe), when lag stays within `maxDelay` (including nonzero `lookahead`), or in DVR mode.
  - Cover open-GOP leading frames after a skipped-to keyframe.
- Run `just check` and `just api-diff --deny`.

Public API: none (behavior-only bug fix). Wire: none.

## Closes

- [#13452](https://github.com/moq-dev/moq/issues/13452)

## Related

- [js/watch: playback runs in a worker, drawing to an OffscreenCanvas](/quest/0.24/watch-worker.md) - offloads decoding in 0.24, while live `#queue` still needs keyframe skipping when decoding falls behind
