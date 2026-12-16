# [M] Sliding-window DVR/VOD playback mode in @moq/watch

## Goal

`@moq/watch` adds a DVR/VOD playback mode on `Player` and `<moq-watch>` that starts at media timestamp `0` (`Start::Time(0)`, reaching the oldest retained group even on pruned recordings), fetches audio and video in a bounded sliding `Range.end` window ahead of the playhead via `SUBSCRIBE_UPDATE` (never subscribing with unbounded `max-delay`), anchors `Sync` to that historical timeline at 1x without live catch-up skips, and reaches a clean ended state on sealed and `Finisher`-finished `moq-archive` recordings.

Non-goals: arbitrary mid-stream `seek(timestamp)` (tracked in open PR [#11970](https://github.com/moq-dev/moq/pull/11970)'s `watch-seek`), variable playback speed ([Variable playback speed on historical playheads in @moq/watch](/quest/0.22.x/watch-playback-speed.md)), and live-to-archive path switching or return-to-live splicing ([DVR rewind](/quest/m4/archive-dvr.md)).

## Plan

Decided 2026-12-15 (maintainer, `/quest-import` of [moq-dev/moq#11955](https://github.com/moq-dev/moq/issues/11955)):
- ✅ Proper DVR/VOD mode using a bounded sliding `Range.end` window ahead of the playhead updated via `SUBSCRIBE_UPDATE` instead of unbounded `max-delay=inf`, starting at timestamp `0` (`Start::Time(0)`) instead of `Start::Oldest` (rejected: unbounded `Start::Oldest`; deferring to [DVR rewind](/quest/m4/archive-dvr.md)).
- ✅ Plan as a standalone foundational DVR-mode quest in `0.22.x` (avoiding conflict with queued PR [#11970](https://github.com/moq-dev/moq/pull/11970)'s `watch-seek.md`); `watch-seek` and [Variable playback speed on historical playheads in @moq/watch](/quest/0.22.x/watch-playback-speed.md) build on this sliding-window DVR engine.

Verified state on `main` (`841ee16fd6`):
- `js/net/src/track.ts:376-420` defines `Range { start?: Start; end?: bigint; priority?: number; order?: Order }`, where a time `start` (`0n`) resolves to the group containing `0` or reaches back to the oldest retained group when pruned (`doc/concept/archives.md:65-72` & `track.ts:408-417`), and `end` stops delivery through the group containing `end`. `Subscriber.update(options)` (`js/net/src/track.ts:8893,9013`) sends `SUBSCRIBE_UPDATE` to advance `Range.end` on the existing subscription without re-subscribing or redelivering already-consumed groups.
- `js/net/src/track.ts:9034-9039` documents that a bounded ordered read returns `undefined` once the current `Range.end` drains, even though widening `Range.end` via `update` resumes reading above that end; today `js/hang/src/container/consumer.ts:403-426` (`Container.Consumer.#run`) treats `undefined` from `ordered.nextItem()` as terminal and exits its read loop permanently, causing `nextMedia` (`js/watch/src/media.ts:69-81`) to report `{ kind: "finish" }`.
- `js/watch/src/media.ts:14-50` (`subscribeMedia`) currently only passes `{ priority, order, start }` without `end`, and rewrites a resolved `seek` time start into a `placed` live join so live expiry still applies.
- `js/watch/src/player.ts:14-95` (`PlayerInput`/`PlayerProps`) and `js/watch/src/element.ts:53-125` (`OBSERVED` attributes) currently only expose live-edge `delay` / `lookahead` / `stretch` controls and always join the live edge.
- `js/watch/src/sync.ts:310-420` (`Sync`) drives playback from `reference`, `delay`, and `floor` (live catch-up skips when trailing the live edge).

Implementation guidance:
- **Public API (`js/watch/src/player.ts`, `js/watch/src/element.ts`)**:
  - Expose an additive playback-mode input on `Player` (e.g., `mode: "live" | "dvr"` or equivalent clear option defaulting to `"live"`, keeping ordinary live joins unchanged) and matching `<moq-watch>` attribute/property.
  - Keep the sliding-window DVR subscription controller cleanly factored inside `@moq/watch` so `watch-seek` (starting from `Start::Time(timestamp)` instead of `0n`) and [Variable playback speed on historical playheads in @moq/watch](/quest/0.22.x/watch-playback-speed.md) can reuse it directly.
- **Keep `Container.Consumer` alive across bounded-window drains (`js/hang/src/container/consumer.ts`, `js/watch/src/media.ts`)**:
  - Centralize bounded-window exhaustion handling in `@moq/hang`'s `Container.Consumer` (and `subscribeMedia` / `nextMedia`) so a drained bounded `Range.end` window does NOT terminate the read loop or falsely report track finish while more media may exist past `Range.end`.
  - Distinguish temporary range exhaustion (where `ordered.nextItem()` returns `undefined` because `Range.end` was reached) from the publisher's declared track end (clean track finish or subscription closure), parking/re-entering `ordered.nextItem()` when `SUBSCRIBE_UPDATE` widens `Range.end` and propagating `{ kind: "finish" }` / `ended` only once the track has actually finished and all buffered frames up to that end have been presented.
- **Sliding `Range.end` subscription engine (`js/watch/src/media.ts`, `js/watch/src/video/decoder.ts`, `js/watch/src/audio/decoder.ts`, `js/watch/src/text/renderer.ts`)**:
  - In DVR/VOD mode, open audio, video (and captions when enabled) subscriptions with `start: 0n` (`Start::Time(0)`), `order: "ascending"`, and a bounded initial `Range.end` of `window` converted to each track's timescale via `track.info()`. Because a pruned recording's first retained group can start past `window` (and `Range.end` excludes keys strictly above `end`, per `rs/moq-net/src/model/subscription/window.rs:1384,1622-1636` and `rs/moq-archive/src/consumer/tests.rs:1332-1341`), bootstrap by advancing `Range.end` via `SUBSCRIBE_UPDATE` on empty drained windows (e.g., doubling the probe horizon until the first retained group arrives or the track ends) rather than stalling on an empty initial window; once the first group arrives with `firstPts`, anchor the sliding window to `firstPts + window` and advance `Range.end` ahead of `sync.now()` from there.
  - Never subscribe with unbounded `max-delay` and never rewrite a DVR time-range subscription into a live-expiring `placed` join.
  - As the playhead (`sync.now()`) advances (or when buffered ahead drops below a low-water threshold), advance `Range.end` via `sub.update({ ranges: [{ start: 0n, end: nextEnd, priority, order: "ascending" }] })` (`SUBSCRIBE_UPDATE`), keeping in-flight media and decode buffers strictly bounded regardless of total recording length.
  - Ensure video rendition switches during DVR playback place the replacement rendition at the current historical playhead with the same bounded `Range.end` window.
  - Propagate clean track finish (`nextMedia` returning `{ kind: "finish" }`) only after the track's declared end is reached and every buffered frame up to that end has been presented, transitioning `video.out.ended`, `audio.out.ended`, and player/broadcast tail state cleanly to ended.
- **Historical `Sync` anchoring (`js/watch/src/sync.ts`)**:
  - Anchor `Sync` to the earliest historical media delivered (supporting nonzero first timestamps on pruned recordings) and advance at 1x real time without live catch-up skips (`floor` jumps must not fire simply because newer archive groups exist ahead of the playhead).
  - Keep A/V synchronized across the full recording, pausing/resuming cleanly without sliding `Range.end` unboundedly while paused.
- **Verification**:
  - Add deterministic manual-clock unit tests in `js/watch/src/` (`media.test.ts`, `sync.test.ts`, `player.test.ts`) verifying bounded `Range.end` advancement via `SUBSCRIBE_UPDATE` (never unbounded `max-delay`), pruned nonzero start timestamps, pause backpressure, A/V alignment, and clean ended state.
  - Add an end-to-end / interop regression test serving a recording longer than the sliding window through `moq-archive` (`archive::Consumer`) with a pruned prefix and nonzero first timestamps (covering both a sealed recording with `.end` present and a growing reader finished externally through `Finisher`, [#11445](https://github.com/moq-dev/moq/pull/11445)), asserting the opening picture and audio pulse, A/V alignment through the final group, clean ended state, and bounded decode buffering (not sized to the recording).
  - Update `js/watch/api/*.api.md` and run `just api-diff --deny js`.

Public API: additive DVR/VOD playback mode input on `Player` (`@moq/watch`) and attribute/property on `<moq-watch>` (`@moq/watch/element`). Wire: none (uses existing moq-lite-07 `Range { start, end }` and `SUBSCRIBE_UPDATE`).

## Related

- [Variable playback speed on historical playheads in @moq/watch](/quest/0.22.x/watch-playback-speed.md) - builds variable-speed playback on this sliding-window DVR engine
- [DVR rewind](/quest/m4/archive-dvr.md) - adds archive-path switching, wall-clock seeking, and return-to-live splicing

## Closes

- [#11955](https://github.com/moq-dev/moq/issues/11955)
