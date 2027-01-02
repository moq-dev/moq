# [M] Drain buffered video on Watch.Player.reset() in live mode

## Goal

Give `Watch.Video.Decoder` a live-mode reset boundary on `Watch.Player.reset()` that discards pre-reset buffered/decoded frames and ignores non-keyframe deltas until a post-reset keyframe arrives, so interrupting an A/V or video-only player re-anchors the clock on post-reset media promptly rather than stalling behind pre-reset video, while leaving DVR mode and ordinary declared pauses unchanged.

Non-goals: changing DVR seek/playback semantics or ordinary declared-pause (`read.kind === "end"`) behavior; changing `Watch.Player.reset()`'s public signature or wire formats; backporting to `origin/release` unless explicitly requested after landing.

## Plan

Imported 2027-01-02 from [#15257](https://github.com/moq-dev/moq/issues/15257), extending the live-mode audio reset boundary from [watch-audio-reset-drain.md](/quest/0/watch-audio-reset-drain.md) to video.

### Verified baseline on `main`

- `js/watch/src/player.ts:758-761`: `Player.reset()` calls only `this.sync.reset()` and `this.audio.reset()`, leaving `Watch.Video.Decoder` holding pre-reset buffered and decoded frames.
- `js/watch/src/video/decoder.ts:375-391`: `startup` computes the video startup span from `#active`'s `first` and `buffered` signals. After `Player.reset()` during a 4 s buffered burst (`delay: 100 ms`, `lookahead: 25 s`, reset at 1 s, next utterance at 5.0–5.6 s in `js/watch/src/turns.test.ts`), pre-reset video frames keep anchoring `startup` near 1.0 s, delaying the next utterance by ~4.7 s.
- `js/watch/src/sync.ts:1213-1234`: `Sync.#runStartup` stays in `"starting"` until every track whose `startup` signal is not `undefined` reports a non-`null` ready span, so leaving video's `startup` as `null` while awaiting a post-reset keyframe mid-GOP would stall audio startup until the next video keyframe arrives.
- `js/watch/api/index.Video.api.md:15-24`: `Video.Decoder` is exported (and reachable via `player.video`) with no `reset()` method yet, while `Audio.Decoder` already exports `reset()`.

### Implementation requirements

Add a live-mode `reset()` boundary to `Watch.Video.Decoder` wired from `Player.reset()`, explicitly preventing all five failure modes:

1. **Keyframe resync after dropping unread frames without stalling audio mid-GOP:** When discarding unread pre-reset encoded frames/groups, arm `#recovery.restart()` (or equivalent keyframe gate) so post-reset non-keyframe delta frames wait cleanly for a post-reset keyframe rather than feeding broken deltas into `VideoDecoder`. While video is waiting for a post-reset keyframe after `reset()`, do NOT block `Sync.#runStartup` (`js/watch/src/sync.ts:1213-1234`) from releasing post-reset audio: either report `undefined` (unparticipating) from video's `startup` signal until a post-reset keyframe arrives so audio anchors immediately and video joins cleanly on the next keyframe, or decode pre-reset frames purely as non-presented references without contributing to `startup` (preferring non-gating `startup` so mid-GOP `Player.reset()` never delays audio by up to a full GOP).
2. **Prevent reordered pre-reset `VideoDecoder` outputs from anchoring `startup`:** Advance a reset epoch/generation across `reset()` so asynchronous or reordered `VideoDecoder` outputs from pre-reset chunks are dropped (and closed cleanly without leaking `VideoFrame` handles) and cannot populate `active.first`, `active.buffered`, or `startup`.
3. **Scope the reset cutoff to the current active instance/publish:** Do not carry a prior reset epoch or timestamp cutoff across a same-path republish or new catalog/track epoch so a fresh publisher restarting timestamps at `0` is never mistakenly filtered out.
4. **Preserve DVR mode and ordinary declared pauses:** Keep DVR mode (`seek()` / buffered VOD timeline) and ordinary declared pauses (`read.kind === "end"` without `Player.reset()`) completely unchanged; ensure all teardown/cancel/close paths remain idempotent with zero leaked `VideoFrame`s or stranded waiters.
5. **Keep API reports in sync:** Export `Video.Decoder.reset()` as an additive public API matching `Audio.Decoder.reset()` (and update `js/watch/api/index.Video.api.md` + docstrings).

### Verification

- Add negative-control tests in `js/watch/src/turns.test.ts` (verified to fail before the fix) covering:
  - Audio + video burst (0–4 s), `Player.reset()` after 1 s, 1 s silence, then 5.0–5.6 s utterance -> next utterance starts promptly (~20 ms, not ~4.7 s late) with audio and video anchored on post-reset media.
  - Mid-GOP A/V reset (reset shortly after a video keyframe inside a multi-second GOP while post-reset audio arrives immediately and the next video keyframe arrives seconds later) -> audio starts promptly without waiting for the next video keyframe, and video resumes cleanly on the next keyframe.
  - Video-only reset -> drops pre-reset frames, ignores post-reset non-keyframe deltas until a post-reset keyframe arrives, then resumes cleanly.
  - Reordered in-flight pre-reset `VideoDecoder` output arriving after `reset()` -> ignored and closed, never re-anchoring `startup`.
  - Same-path republish after `Player.reset()` restarting at timestamp `0` -> plays normally with no stale cutoff.
  - DVR mode and ordinary declared pauses -> unchanged.
- Run `just js fast watch` and `just ci`.

Public API: additive (adds `Watch.Video.Decoder.reset()` matching `Watch.Audio.Decoder.reset()`, updating `js/watch/api/index.Video.api.md`). Wire: none.

## Required

- [Drain queued audio on Watch.Player.reset()](/quest/0/watch-audio-reset-drain.md) - establishes the live-mode `Player.reset()` contract and `turns.test.ts` baseline

## Closes

- [#15257](https://github.com/moq-dev/moq/issues/15257)

## Related

- [Port Watch.Audio.Decoder.reset() drain fix to 0.22 release](/quest/0.22.0/release/port-watch-audio-reset.md) - `0.22.x` audio-only backport intentionally kept separate from video reset
