# [M] Render cea608 text tracks in @moq/watch

## Goal

`@moq/watch` decodes and displays `format: "cea608"` catalog text tracks
through its existing `text` track path (the `captions` attribute and
`controls.text.target` track-name selector), preserving pop-on, roll-up,
paint-on, positioning, and colors with no public API break and no H.264/H.265
SEI parsing in the player.

## Plan

Decided 2026-12-02 (maintainer, `/quest-plan`):

- ✅ Render `format: "cea608"` tracks inside `@moq/watch`'s existing text
  pipeline with no public API changes (`captions` and `controls.text.target`
  stay track-name strings; rejected: decoding SEI inside `Video.Decoder`,
  breaking `controls.text.target` into a `{ kind: "track" | "cea608" }` union,
  or adding a mutually-exclusive `cea608` element attribute as in
  [moq-dev/moq#10361](https://github.com/moq-dev/moq/pull/10361)).
- ✅ Plan `cea608` rendering first, with `cea708` following in
  [caption-708](/quest/m4/caption-708.md).

Implementation guidance:

- Add `"cea608"` to `RENDERABLE` in `js/watch/src/text/source.ts`.
- Add a pure CEA-608 byte-pair decoder (no DOM, no timers; handling pop-on,
  roll-up, paint-on, parity/noise tolerance, positioning, and colors) and a DOM
  grid renderer (using `textContent` only, never `innerHTML`) wired into
  `js/watch/src/text/renderer.ts` when `config.format === "cea608"`.
- **Sequential group ingestion:** unlike `vtt`/`utf8` (where `Text.Renderer`
  spawns one concurrent reader task per group for self-contained cues), the
  `cea608` path reads groups one at a time in sequence order so stateful byte
  pairs never interleave across groups. Reset the 608 decoder whenever a group
  sequence gap (e.g. a skipped group under max delay), track switch, or
  discontinuity occurs. Cold joins start at the subscribed group's first frame
  and render once the next complete caption sequence establishes fresh state;
  video ABR rendition switches leave captions untouched.
- Present decoded caption states against the shared media playhead.
- [moq-dev/moq#10361](https://github.com/moq-dev/moq/pull/10361)'s pure 608
  decoder (`js/watch/src/text/cea608/{decoder,model}.ts`), grid renderer
  (`js/watch/src/text/grid.ts`), and ffmpeg-oracled test harness
  (`test/cc608/`) are a direct starting point once moved from `Video.Decoder`
  into `Text.Renderer` (dropping `sei.ts`, `service.ts`, `target.ts`,
  `Video.Decoder` hooks, and the `cea608` attribute).
- Add an end-to-end test (`test/cc608`) that imports a generated CEA-608 H.264
  stream with `moq import`, verifies the catalog publishes a `cea608` text
  track, and verifies `@moq/watch` renders its cues on time using
  `captions="<track>"` against ffmpeg's 608 decoder as oracle.

Public API: none (`captions` attribute and `controls.text.target` stay
unchanged). Wire: none (uses `format: "cea608"` defined by
[caption import](/quest/m3/transcribe/caption-import.md)).

## Closes

- [#9442](https://github.com/moq-dev/moq/issues/9442) - a player wants to draw a feed's in-band A/53 captions

## Required

- [Extract CEA-608 captions as text tracks](/quest/m3/transcribe/caption-import.md) - defines `format: "cea608"` and produces the extracted caption tracks

## Related

- [Extract and render CEA-708 captions](/quest/m4/caption-708.md) - follow-up adding `cea708` rendering beside `cea608`
