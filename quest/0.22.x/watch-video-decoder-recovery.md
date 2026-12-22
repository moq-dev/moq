# [M] Recover from video decoder errors with restart, fallback, and Retry

## Goal

In `@moq/watch`, a WebCodecs video decoder error no longer ends video playback
for good behind a buffering spinner and a `LIVE` badge: the decoder restarts
once at the next keyframe; if it fails again, automatic selection tries another
working rendition while a manually pinned rendition stays pinned; and once no
working rendition remains (or the pinned rendition fails after its restart),
`<moq-watch-ui>` stops the spinner and `LIVE` badge and shows a plain error
notice with a Retry button that restarts decoding.

Non-goals: audio decoder errors (audio latch stays out of scope); retrying read
or setup errors; adding a new public UI state signal (the upcoming
`player.out.state` work from
[#12923](https://github.com/moq-dev/moq/issues/12923) will absorb error
display).

## Plan

Decided 2026-12-22 (maintainer, `/quest-import` on
[#12920](https://github.com/moq-dev/moq/issues/12920)): ✅ restart a failed
video decoder once at the next keyframe, then try another working rendition,
then show the error with a Retry button (rejected: only showing the error
without automatic recovery).

Decided 2026-12-22 (maintainer, `/quest-import`): ✅ respect a manually pinned
quality (`target?.name`): restart once at the next keyframe, then show the
error and Retry button without switching renditions (rejected: overriding the
pinned quality).

- **One-shot keyframe restart on decoder errors (`js/watch/src/video/decoder.ts`)**:
  - Separate WebCodecs decoder errors (`VideoDecoder` `error` callback at
    `decoder.ts:995-998`) from read/setup errors (`#spawn` catch at
    `decoder.ts:1040-1049`): only decoder errors trigger the keyframe restart;
    read and setup errors fail immediately as today.
  - On the first `VideoDecoder` error callback in a `Rendition`: count the
    decode error, discard the dead `VideoDecoder` and stale queued chunks, arm
    `Recovery.gap()` (`js/watch/src/video/recovery.ts`) so deltas are skipped
    until the next keyframe, and construct and `#configure` a fresh
    `VideoDecoder` at that keyframe without tearing down the open track
    subscription or resetting the shared clock.
  - Allow at most one automatic restart per rendition attempt (reset when the
    rendition changes, the broadcast changes or republishes, or the user clicks
    Retry). On a second decoder error, surface `rendition.error` to `Decoder`
    (`decoder.ts:491`, `:548`, `:577-592`).
  - Keep handover isolation: an outgoing rendition failing during a switch does
    not block or poison the selected replacement (`decoder.ts:577-592`).
- **Rendition fallback and pinned-quality rule (`js/watch/src/video/source.ts`, `decoder.ts`)**:
  - Track failed renditions internally on `Video.Source`, scoped to the current
    catalog broadcast and media identity (mirroring `Source.#observed` at
    `source.ts:253-276` and `failureMoved` at `media.ts:224-229`), clearing on
    source/broadcast change or explicit Retry.
  - When the selected rendition fails after exhausting its single restart:
    - If quality is not manually pinned (`!target?.name`): mark that rendition
      failed on `Source` and exclude failed renditions before `choose(...)`
      (`source.ts:223-240`) so selection tries the next working rendition
      (including lower-`preference` codecs if all top-preference renditions
      fail). Leave `source.out.available` unchanged so the Quality tab still
      lists every supported rendition for manual selection.
    - If quality is manually pinned (`target?.name`): do not exclude or switch
      renditions; latch the error on `video.out.error` right after the single
      restart fails.
    - If no unfailed enabled rendition remains in automatic mode: do not emit
      `NotSupportedError` on `source.out.error`; latch the decode failure on
      `video.out.error` (`decoder.ts:365-372`, `:577-592`), close the failed
      subscription, clear the picture, and release video's clock hold.
  - Add an `@internal` `retry()` method on `Video.Decoder` (no new public API)
    that clears `Source`'s failed-rendition exclusions and the latched failure
    and restarts decoding for the current selection.
- **UI notice + Retry button (`js/watch/src/ui/`)**:
  - Read `video.out.error` in `js/watch/src/ui/indicators.ts:71-101`
    (internally; no new public UI state signal).
  - While `video.out.error` is set: suppress the video-stall buffering spinner
    (`indicators.ts:52`) and the misleading `LIVE` badge
    (`indicators.ts:20-28`), log the raw error to the console if not already
    logged, and display a plain error notice with a Retry button wired to
    `watch.video.retry()`. Hide `centerPlay` and `hiddenIndicator` while the
    notice is shown so center overlays do not stack.
  - Coordinate the shared Retry notice/button pattern in
    `js/watch/src/ui/components/` and `js/watch/src/ui/styles/notice.css` with
    [browser-first-dial-recovery](/quest/0.22.x/browser-first-dial-recovery.md):
    whichever quest lands first adds the reusable notice/button pattern, and the
    second reuses it with its own click action.
- **Docs & overlap**:
  - Update `doc/lib/js/watch.md:71-75` to describe the video restart, automatic
    rendition fallback, pinned-quality behavior, and Retry recovery (noting that
    audio remains fatal until another source or rendition is selected).
  - Open PR [#13000](https://github.com/moq-dev/moq/pull/13000)
    (`quest/0.22.x/watch-switch-step-back`) also modifies
    `js/watch/src/video/decoder.ts` (`#publish`, `#runActive`, `#onBreak`);
    coordinate cleanly if it lands first (not a blocker).
- **Tests**:
  - Update existing latch tests in `js/watch/src/video/decoder.test.ts:1043-1203`
    where they assume the first `EncodingError` latches immediately, and add
    coverage for:
    - Single `EncodingError` rebuilds `VideoDecoder` at the next keyframe and
      resumes rendering without setting `video.out.error` or resetting the
      clock.
    - Second `EncodingError` on the same rendition (unpinned) falls back to
      another working rendition and resumes playback.
    - Every rendition failing latches `video.out.error`, clears the picture, and
      leaves `source.out.error` undefined.
    - Manually pinned rendition (`target.name`) restarts once at the next
      keyframe, then latches `video.out.error` without switching renditions.
    - Read/setup errors (`#spawn`) still latch immediately without restarting.
    - Retry clears exclusions and the latched error and resumes decoding (for
      both exhausted unpinned renditions and a failed pinned rendition).
    - `<moq-watch-ui>` hides the spinner and `LIVE` badge when `video.out.error`
      latches, shows the error notice + Retry button, and triggers video retry
      on click.

Public API: none. Wire: none.

## Closes

- [#12920](https://github.com/moq-dev/moq/issues/12920)

## Related

- [Recover a browser page after its first connection fails](/quest/0.22.x/browser-first-dial-recovery.md) - shares the Retry button notice pattern in `js/watch/src/ui/`
- [Stop rendition switches from stepping the picture back](/quest/0.22.x/watch-switch-step-back.md) - overlaps in `js/watch/src/video/decoder.ts` (open PR #13000)
