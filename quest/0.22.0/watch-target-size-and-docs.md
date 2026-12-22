# [S] Keep explicit video.target sizes across resizes and update buffered playback docs

## Goal

A size the embedder explicitly sets on `video.target` always beats and survives
`<moq-watch>` element resizes, and `doc/lib/js/watch.md:376-377` ("Buffered
playback") matches [moq-dev/moq#12623](https://github.com/moq-dev/moq/pull/12623)
(waiting video stays encoded, capped at `MAX_DECODED` = 4).

## Plan

Decided 2026-12-21 (maintainer, `/quest-import` of
[moq-dev/moq#12926](https://github.com/moq-dev/moq/issues/12926)):

- ✅ Fix the resize overwrite on `video.target` and the stale buffered-playback
  doc text here, and close `#12926` once landed (rejected: keeping `#12926` open
  for `@moq/room` `Local` accepting `connection`, which was dropped as
  overlapping inputs better suited to a `0.23` breaking redesign).
- Five of `#12926`'s nine bullets are already fixed in
  [moq-dev/moq#12988](https://github.com/moq-dev/moq/pull/12988) (audio bar
  stall, fullscreen button, inline `display`/`position` vs page CSS/`hidden`,
  latency label, same-size rendition titles).
- The remaining LIVE-badge-while-paused-or-rewound bullet is folded into
  `player.out.state` (planned separately on `quest-import/watch-playback-state`).

Implementation:

- **Separate element size from embedder `video.target`** (`js/watch/src/element.ts`,
  culprit [moq-dev/moq#1411](https://github.com/moq-dev/moq/pull/1411)):
  - `updateDimensions` (`js/watch/src/element.ts:414-422`) currently mutates
    `this.controls.video.target` directly on initial mount and every
    `ResizeObserver` callback, overwriting any `width` or `height` the embedder
    set.
  - Store the element's DPR-scaled measured box in a private signal (e.g.
    `#size`, updated by `ResizeObserver` and initial `getBoundingClientRect()`
    and cleared on unmount) and wire a `Derived` `target` into `new Player(...)`
    (`js/watch/src/element.ts:310-316`, matching how `controls.audio.muted` is
    derived at lines 320-324 without mutating the user's control).
  - Never mutate `this.controls.video.target` on resize. When the embedder sets
    an explicit `width` or `height` on `controls.video.target`, pass their
    target through without injecting `#size` (so a partial cap like
    `{ width: 1280 }` is not overridden or aspect-skewed by the element's box).
    When neither `width` nor `height` is set (e.g. `undefined`, `{ pixels }`,
    `{ name }`, or `{ bitrate }`), merge `#size` into the derived target so
    element-sized ABR, pixel ceilings on small tiles, and phone-rotation
    orientation tracking keep working and immediately resume if the embedder
    clears their explicit `width`/`height`.
- **Update docs** (`doc/lib/js/watch.md`):
  - Lines `376-377` ("Buffered playback", stale since
    [moq-dev/moq#12623](https://github.com/moq-dev/moq/pull/12623)): replace the
    claim that video waits as decoded pictures holding decoder memory with the
    current behavior: waiting video also stays encoded, keeping at most
    `MAX_DECODED` (4) decoded pictures parked or in flight
    (`js/watch/src/video/decoder.ts:33,1190`).
  - Lines `272-276`: clarify that `<moq-watch>` supplies its rendered size to
    selection only when the embedder has not set `width` or `height` on
    `controls.video.target`, without writing into `controls.video.target`.

Verify in `js/watch/src/element.test.ts` (stubbing `ResizeObserver` to trigger
resizes) that:
- an explicit `width` or `height` on `el.controls.video.target` set before or
  after mount survives resizes and is what `el.video.source.in.target` observes,
- clearing the explicit `width`/`height` restores the measured element
  dimensions,
- a `{ pixels }` target keeps combining with the measured element dimensions on
  resize, and
- picking a rendition `name` and returning to Auto (as `quality.ts` does) keeps
  tracking resizes.

Public API: none. Wire: none.

## Waiting

- moq-dev/moq: [moq-dev/moq#12988](https://github.com/moq-dev/moq/pull/12988) merges (fixes five other bullets of `#12926` and edits `js/watch/src/element.ts` and `js/watch/src/element.test.ts`); check with `gh pr view 12988 -R moq-dev/moq`

## Closes

- [#12926](https://github.com/moq-dev/moq/issues/12926)
