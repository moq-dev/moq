# [M] A finished track stays in the hang catalog with its start and end

## Goal

When a publisher cleanly finishes a track, its catalog entry stays listed with
the rendition window [hang rendition windows](/quest/0.23.0-wire/hang-rendition-window.md)
defines: `start` at its first frame's presentation time and `end` at its last
frame's exclusive presentation end. This covers every track kind, video, audio,
text, and data tracks, across Rust (`rs/hang`, and `rs/moq-mux`'s catalog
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
- Retained finished entries leave the catalog under the broadcast-level
  retention cutoff that hang rendition windows defines, so the catalog stays
  bounded however many tracks a broadcast finishes.

## Plan

Decided 2026-12-08 (maintainer, on
[moq-dev/moq#10642](https://github.com/moq-dev/moq/pull/10642#issuecomment-7502548126)):
✅ fix the final-caption gap with a catalog end mark covering every track kind,
across Rust, JS, and the hang draft (rejected for that PR: holding the last
caption a fixed time past its start; a single-frame flash on the first tick
past it).

This builds on [hang rendition windows](/quest/0.23.0-wire/hang-rendition-window.md),
which owns the field shape (`start`, `end`, `timescale`), entry `version: 5`,
the retention cutoff, and playhead-aware selection. It sits in `0.23.0-wire`
beside it, since `RELEASE.md` counts any change to the hang catalog JSON as a
wire change.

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

## Waiting

- moq-dev/moq: https://github.com/moq-dev/moq/pull/10642 merges, adding the `cea608` renderer, `Timeline.finish`, and `just test cc608` that the player step and tests change; check with `gh pr view 10642 --repo moq-dev/moq --json state`

## Required

- [Hang rendition windows](/quest/0.23.0-wire/hang-rendition-window.md) - defines `start`, `end`, `timescale`, and the retention cutoff this sets on a clean finish

## Related

- [caption-708](/quest/m4/caption-708.md) - `cea708` captions have the same final-caption gap
- [moq-dev/moq#10642](https://github.com/moq-dev/moq/pull/10642) - renders `cea608` and documents the final-caption gap this closes
