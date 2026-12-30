# [M] A finished track stays in the hang catalog with its start and end

## Goal

When a publisher cleanly finishes a track, its catalog entry stays listed with
the rendition presentation window: `start` at its first frame's presentation
time and `end` at its last frame's exclusive presentation end, with
`timescale` defaulting to milliseconds. This covers every track kind, video,
audio, text, and data tracks, across Rust (`rs/hang`, and `rs/moq-mux`'s catalog
lifecycle and importers), JS (`js/hang`), and the hang draft
(`drafts/draft-lcurley-moq-hang.md`).

The observable outcome: `@moq/watch` holds a final CEA-608 pop-on caption that
has no clear after it until the track's declared `end`, instead of never drawing
it. The `cea608` renderer that
[moq-dev/moq#10642](https://github.com/moq-dev/moq/pull/10642) adds ends a
finished track's captions in `Timeline.finish`
(`js/watch/src/text/cea608/timeline.ts`) where the other media had reached when
the finish arrived, since a `cea608` frame carries no duration and a data track
has no in-band end.

Boundaries:

- Only a clean finish sets the window, and it fills only the bounds the
  publisher has not already declared (a barge-in `end` set before the finish
  stays). A track that ends unfinished (reset or failed) is removed from the
  catalog as today.
- A finished entry carries entry `version: 5`, as the required quest rules for
  any window, so a hang-04 reader skips it; that compatibility cost and its
  fallback (an unwindowed rendition alongside) are the required quest's.
- Retained finished entries leave the catalog under this quest's broadcast-level
  retention cutoff, so the catalog stays bounded however many tracks a broadcast
  finishes.

## Plan

Decided 2026-12-08 (maintainer, on
[moq-dev/moq#10642](https://github.com/moq-dev/moq/pull/10642#issuecomment-7502548126)):
✅ fix the final-caption gap with a catalog end mark covering every track kind,
across Rust, JS, and the hang draft (rejected for that PR: holding the last
caption a fixed time past its start; a single-frame flash on the first tick
past it).

The presentation-window fields (`start`, `end`, and `timescale`) and entry
`version: 5` compatibility rule are part of the same Hang catalog change. This
quest owns the finished-track lifecycle and the broadcast-level retention
cutoff. It sits in `0.23` because `RELEASE.md` counts any change to the Hang
catalog JSON as a wire change.

### Retention ownership

`moq-lite` `Max Age` cannot expire a single-turn retired track without a
successor group on that track. Publishers therefore apply a broadcast-level
history cutoff here, using both a duration from current media or wall time and a
maximum count `N` of retained ended renditions. The oldest ended renditions are
evicted first, together with their catalog entries and underlying media tracks.
This policy is independent of the Hang window fields and keeps publisher
catalogs and track caches bounded.

Schema (`drafts/draft-lcurley-moq-hang.md`, `rs/hang`, `js/hang`):

- Extend the same optional `start`, `end`, and `timescale` to data track
  entries (Data Tracks), with the same ranges, `version: 5` rule, and malformed
  cases, and mirror the field names in `rs/hang` and `js/hang` with parity
  tests in `js/hang/src/catalog/parity.test.ts`. A data payload has no
  duration, so a data track's `end` is what its application passes when it
  finishes the track.

Publisher (`rs/moq-mux`):

- The rendition lifecycle (`catalog/tracks.rs`) gains an explicit
  `Rendition::finish(self, end)` that sets the window and keeps both the entry
  and its reserved name until the retention cutoff evicts them, so a new
  rendition cannot take over a retained name. Plain drop (`Drop`, which cannot
  tell a clean finish from a reset) stays the remove path. The data track
  producers (`Producer::json_stream` and the like) take the caller's `end` the
  same way.
- Importers supply `end` from what the source declares: an fMP4 or CMAF sample
  duration, an MKV block duration, or the end of the source's presentation for
  a track whose frames carry none (such as `cea608` with no trailing sample
  duration). An importer that cannot know a track's end (raw H.264 frames carry
  no duration) leaves its entry listed without a window, as today, rather than
  guessing one.
- `rs/moq-mux`'s MSF conversion leaves a finished entry out of the MSF catalog
  only when a live track has replaced its rendition, so MSF readers never pick
  a finished track over its live replacement (`js/watch/src/msf.ts` selects an
  MSF track without reading `isLive`, so marking it `isLive: false` would not
  stop that). A finished entry keeps its reserved name, so a replacement can't
  match it by name: a live entry of the same kind (video, audio, text, or data)
  replaces it. A finished entry with no live replacement stays listed, so an MSF
  Watch client joining during an fMP4 import's `--linger` still finds its
  tracks.

Player (`js/watch`):

- The `cea608` renderer passes the entry's `end` to `Timeline.finish` instead of
  `sync.out.timestamp` once the catalog sets it, keeping the current point
  while it has not arrived. Update the `Timeline.finish` doc comment that
  records the gap.

Tests:

- A `js/watch` timeline test: a final pop-on at 12 s with no clear after it,
  finished with `end` at 15 s, draws from 12 s to 15 s and nothing after.
- Extend `just test cc608` (added by moq-dev/moq#10642) with a fixture whose last pop-on caption has no
  trailing clear, and check the player draws it until the track's end.
- `moq-mux` lifecycle tests: a clean finish sets the window and keeps the entry,
  a reset removes it, and a data track entry gets the same window.

## Related

- [moq-dev/moq#10642](https://github.com/moq-dev/moq/pull/10642) - renders `cea608` and documents the final-caption gap this closes
