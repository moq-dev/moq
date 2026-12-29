# [XS] Record LL-HLS part byte sizes from FRAG_LOADED in ll-hls.browser.ts

## Goal

Fix `test/video/ll-hls.browser.ts` so `player::low_latency` correlates
`Hls.Events.BUFFER_APPENDED` video part appends against part byte sizes
captured on `Hls.Events.FRAG_LOADED` (where `hls.js@1.7.5` delivers the actual
loaded `part` and `payload` synchronously) instead of reading stale
`part.stats.total` from `BUFFER_APPENDED`, without reclassifying part appends
as whole segments or relaxing `report.parts` or `report.segments` assertions.

Non-goals: weakening `report.parts` / `report.segments` assertions, changing
`moq-hls` server part delivery, or modifying the separate `video.onwaiting`
final-segment `hls.js` workaround tracked in
[hlsjs-ll-final-segment-freeze.md](/quest/parked/hlsjs-ll-final-segment-freeze.md).

## Plan

Follow the [epic's rules](/quest/0.22.0/test-flakes-13/README.md) (no retries,
raised timeouts, or weakened assertions; never load the host CPU to reproduce).

Provenance: [#14980](https://github.com/moq-dev/moq/issues/14980) found this
flake on a local busy-host run of `just test hls-player` on unmodified `main`
(while validating `#14975`); Nightly passes `hls-player` on its quieter runner,
so per [quest/README.md](/quest/README.md) this tracks in `0.22.0/test-flakes-13`
rather than `quest/0/`.

Verified root cause in `hls.js@1.7.5` (pinned in `test/video/package.json:25`):

- Whole-fragment loads (`fragmentLoader.load`) always pass `part: null`
  (`chunkMeta.part = -1` at `hls.js/dist/hls.js:10782`, `10833`, `29803`,
  `14077`, and `14377`).
- In [#14980](https://github.com/moq-dev/moq/issues/14980), `frag 6 part 0`
  (`part.stats {loaded: 0, total: 0, loading: {start: 0}}`,
  `frag.stats {loaded: 254002, chunkCount: 4}`) **was** loaded as a part (4
  parts of a 2 s @ 1 Mbps segment = ~254 KB, `chunkCount: 4`).
- `part.stats` is zeroed only because `_doFragLoad` (`hls.js:14136`) captures
  `part = partList[partIndex]` before awaiting `loadInitSegmentIfNeeded(frag)`
  (`hls.js:14154-14162`). During that await, a playlist reload runs
  `mergeDetails` (`hls.js:23016` -> `13109-13114`), copying the still-zeroed
  `oldPart.stats` onto `newPart.stats`. Next, `loadPart` (`hls.js:10899`)
  reassigns `oldPart.stats = loader.stats`, leaving `newPart.stats` zeroed.
  Later, `getCurrentContext` (`hls.js:14377-14384`) looks up `newPart` from
  `level.details.partList` (copying `fragCurrent.stats` to `frag.stats`, but
  not `part.stats`), so `BUFFER_APPENDED` delivers `newPart` with zeroed
  `part.stats`.
- Regressed in [#14725](https://github.com/moq-dev/moq/pull/14725)
  (`01f6e8c022`), which switched `test/video/ll-hls.browser.ts:58` from
  `part.byteRange` to `part.stats.total`.

Explicit pitfalls to avoid:

- **Do not adopt [#14980](https://github.com/moq-dev/moq/issues/14980)'s
  proposed `part.stats.loading.start > 0` branch:** reclassifying
  `part.stats.loading.start === 0` into `segments.push(frag.end)` misclassifies
  a genuinely part-loaded live segment as a whole segment and false-fails
  `assert(report.segments.every((end) => end <= report.complete))`
  (`test/video/ll-hls.browser.ts:114`) whenever it hits a segment past
  `report.complete`.
- **Do not blindly read `chunkMeta.size` on flush appends:**
  `_handleFragmentLoadComplete` flushes with `size = 0` (`hls.js:14077`).
- **Do not record directly into `report.parts` on `FRAG_LOADED`:**
  `report.parts` proves parts were appended to the video `SourceBuffer`;
  counting loads before `BUFFER_APPENDED` would pass even if a loaded part were
  never appended.
- **Do not touch the separate `video.onwaiting` final-segment workaround** at
  `test/video/ll-hls.browser.ts:70-78` (tracked in
  [hlsjs-ll-final-segment-freeze.md](/quest/parked/hlsjs-ll-final-segment-freeze.md)).

Steps:

1. Update `test/video/ll-hls.browser.ts:54-62` (exercised by
   `rs/moq-hls/tests/integration/player.rs:601-700`) to capture main/video part
   byte sizes on `Hls.Events.FRAG_LOADED` (`hls.js:14271`, where `hls.js`
   delivers the actual loaded `data.part` and `data.payload.byteLength` /
   `data.part.stats.total` for `frag.type === "main"`, `frag.sn !== "initSegment"`,
   and `part != null`), keyed by `(frag.level, frag.sn, part.index)`. On
   `Hls.Events.BUFFER_APPENDED` (`type === "video"`, `frag.sn !== "initSegment"`,
   `part != null`), push the correlated loaded byte size (failing closed with
   `0` if no positive load was recorded for that part).
2. Keep the existing `report.start < report.complete`,
   `report.parts.length > 0 && report.parts.every((bytes) => bytes > 0)`, and
   `report.segments.every((end) => end <= report.complete)` assertions at
   `test/video/ll-hls.browser.ts:112-114` unchanged.
3. Verify under `just test hls-player` (`player::low_latency`) that the stale
   `part.stats.total === 0` case maps to its positive `FRAG_LOADED` byte size
   and passes across repeated unpinned and 4-CPU-pinned runs (matching
   `#14980`'s 4-CPU repro without starving real-time playback or loading the
   host CPU).

Public API: none. Wire: none.

## Related

- [#14980](https://github.com/moq-dev/moq/issues/14980) - reported issue (closed by the sibling audio-stall quest once both halves land)
- [hlsjs-ll-final-segment-freeze.md](/quest/parked/hlsjs-ll-final-segment-freeze.md) - separate `video.onwaiting` final-segment `hls.js` workaround at `test/video/ll-hls.browser.ts:70-78`
- [hls-player-audio-boundary-stalls.md](/quest/0.22.0/test-flakes-13/hls-player-audio-boundary-stalls.md) - sibling quest owning `## Closes` for `#14980`
